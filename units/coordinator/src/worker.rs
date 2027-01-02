//! The read-only picker from routing/worker.rs. Each offer in the mix is
//! an ordered group of eligible accounts, in place of a standing seat pool.
use crate::{
    Cause, Complexity, Counts, NotInMix, Policy, Refusal, Snapshot, Task, Tuning, UsageRecord,
    allowance::{Login, Offered},
    cap::of_task,
    cause,
    review_facts::{Change, Fact},
    review_judge::possible,
    review_policy,
};
use hgl_ai_kit::Time;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
pub struct Worker {
    #[serde(flatten)]
    pub task: Task,
    pub role: String,
}

impl Worker {
    pub fn parts(&self) -> Value {
        json!(self.seat())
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

pub(crate) fn review(role: &str) -> bool {
    role == "review" || role.starts_with("review-")
}

/// Why a worker of before the reopening is not bound yet.
pub(crate) const NOT_CLEARED: &str =
    "the issue was opened again, and the bridge has yet to clear its earlier worker";

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Binding {
    pub number: u64,
    pub host: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

#[derive(Default, Debug, Deserialize)]
#[serde(default)]
pub struct Rules {
    /// The document that they are of. None: nothing may be kept by them.
    #[serde(skip)]
    pub(crate) doc: Option<std::sync::Arc<hgl_ai_kit::Doc>>,
    pub(crate) flow: Value,
    pub(crate) waivers: Value,
    pub models: BTreeMap<String, Model>,
    pub queue_priority: Vec<String>,
    pub tasks_in_hand: Option<usize>,
    pub accounts: BTreeMap<String, Account>,
    pub mix: Vec<Row>,
    pub fleet: Fleet,
    pub seat: Vec<Control>,
    pub dispatch_hold: Holds,
    pub stall_limits: StallLimits,
    pub usage_dispatch: Policy,
    /// By repository, the labels that its tasks start by.
    pub start_labels: BTreeMap<String, Vec<String>>,
    pub triage: Triage,
    lander: LanderRules,
    /// The repositories that the rules name.
    pub repos: Vec<String>,
    /// By repository. A frozen one starts no task.
    pub freezes: BTreeMap<String, Value>,
    #[serde(deserialize_with = "refill_section")]
    refill: Section,
    /// Absent, or not readable: no reviewer of a writer's family counts.
    #[serde(deserialize_with = "review_rows")]
    pub review: Option<review_policy::Policy>,
}

#[derive(Default, Debug, Deserialize)]
#[serde(default)]
struct LanderRules {
    hold_labels: BTreeMap<String, Vec<String>>,
}

/// When the triage seat goes through a repository's open issues.
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct Triage {
    /// None: no pass starts.
    pub repos: BTreeSet<String>,
    pub new_issues: usize,
    pub schedule: String,
}

/// The contract's values for what the rules leave out.
impl Default for Triage {
    fn default() -> Self {
        Self {
            repos: BTreeSet::new(),
            new_issues: 10,
            schedule: "triage".into(),
        }
    }
}

/// When and for what triage is asked for more work.
#[derive(Debug, Deserialize)]
pub struct Refill {
    pub repos: Vec<String>,
    /// The preferred logins.
    pub accounts: Vec<String>,
    pub window: String,
    pub target_pct: f64,
    pub least_free: usize,
    pub most_tasks: usize,
    pub every_seconds: u64,
    pub labels: Vec<String>,
    pub unblock: bool,
}

/// The section `refill`, or why it cannot be read. A fault in it stops nothing
/// else of the rules.
type Section = Option<Result<Refill, String>>;

fn refill_section<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Section, D::Error> {
    let section = Value::deserialize(d)?;
    if !section.is_null() && !section.is_object() {
        return Ok(Some(Err("it is not a table".into())));
    }
    if section.get("enabled").is_none_or(|on| *on == false) {
        return Ok(None);
    }
    if section["enabled"] != true {
        return Ok(Some(Err("enabled is not true or false".into())));
    }
    let read = Refill::deserialize(section);
    Ok(Some(read.map_err(|e| e.to_string())))
}

impl Rules {
    /// The revision that they were read at, and when it was written. What is kept by
    /// them is good for it alone.
    pub(crate) fn at(&self) -> Option<(hgl_ai_kit::Revision, hgl_ai_kit::Time)> {
        self.doc.as_ref().map(|doc| (doc.revision, doc.created))
    }

    /// What the rules ask for, or why it cannot be done. None: it is off.
    pub(crate) fn refilling(&self) -> Result<Option<&Refill>, String> {
        let set = match &self.refill {
            None => return Ok(None),
            Some(Err(why)) => return Err(why.clone()),
            Some(Ok(set)) => set,
        };
        let listed = |what: &str, names: &[String], known: &dyn Fn(&String) -> bool| {
            if names.is_empty() {
                return Err(format!("{what} is empty"));
            }
            for (i, name) in names.iter().enumerate() {
                if names[..i].contains(name) {
                    return Err(format!("{what} has {name} twice"));
                }
                if !known(name) {
                    return Err(format!("the rules have no entry in {what} for {name}"));
                }
            }
            Ok(())
        };
        listed("repos", &set.repos, &|r| self.repos.contains(r))?;
        let login = |a: &String| self.accounts.contains_key(a);
        listed("accounts", &set.accounts, &login)?;
        if !(set.target_pct > 0.0 && set.target_pct <= 100.0) {
            return Err("target_pct is not above 0 and up to 100".into());
        }
        let least = [set.least_free, set.most_tasks];
        if least.contains(&0) || set.every_seconds == 0 {
            return Err("least_free, most_tasks and every_seconds must be 1 or more".into());
        }
        Ok(Some(set))
    }
}

/// The limits of the rules that the coordinator itself keeps.
#[derive(Default, Debug, Deserialize)]
#[serde(default)]
pub struct StallLimits {
    pub not_run_wait: Option<String>,
    /// None: the host file's figure holds.
    pub not_run_tries: Option<usize>,
}

fn review_rows<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<review_policy::Policy>, D::Error> {
    Ok(review_policy::Policy::decode(&Value::deserialize(d)?).ok())
}

#[derive(Default, Debug, Deserialize)]
pub struct Fleet {
    #[serde(default)]
    prefer: Vec<Preference>,
    #[serde(default)]
    pub open_prs: BTreeMap<String, usize>,
    #[serde(default)]
    pub bridge_hosts: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct Preference {
    work: Option<String>,
    class: Option<Complexity>,
    hours: Option<String>,
    #[serde(default)]
    models: Vec<String>,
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

impl Account {
    /// Whether this account, by its name in the rules, is one of `out`.
    pub(crate) fn signed_out(&self, name: &str, out: &BTreeSet<Login>) -> bool {
        out.iter().any(|l| l.host == self.host && l.login == name)
    }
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
    pub effort: Option<String>,
}

#[derive(Default, Debug, Deserialize)]
pub struct Control {
    pub tier: Option<String>,
    pub profile: Option<String>,
    pub family: Option<String>,
    pub runtime: Option<String>,
    pub role: Option<String>,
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
    pub(crate) fn covers(&self, worker: &Worker, host: &str, login: Option<&str>) -> bool {
        let mut over = self.over(&worker.role, Some(worker), host, login);
        over.next().is_some()
    }

    /// The holds that keep a worker of this role from the account. Without a
    /// `worker`, one on a task or a seat is left out: it is of no account.
    pub(crate) fn over<'a>(
        &'a self,
        role: &'a str,
        worker: Option<&'a Worker>,
        host: &'a str,
        login: Option<&'a str>,
    ) -> impl Iterator<Item = &'a Value> {
        // Rules owns expiry. Only the revision removing a hold releases it.
        self.holds.iter().filter(move |hold| {
            let target = &hold["covers"];
            match target["kind"].as_str() {
                Some("fleet") => true,
                Some("host") => target["host"] == host,
                Some("account") => target["account"].as_str() == login,
                Some("role") => target["role"] == role,
                Some("task") => worker.is_some_and(|w| {
                    target["task"]["repo"] == w.task.repo && target["task"]["issue"] == w.task.issue
                }),
                Some("seat") => {
                    target["seat"]["kind"] == "worker"
                        && worker.is_some_and(|own| {
                            serde_json::from_value::<Worker>(target["seat"].clone())
                                .is_ok_and(|w| w == *own)
                        })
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
    pub snapshot: &'a Snapshot,
    pub usage: &'a [UsageRecord],
    /// These get no worker, whatever their last figures say.
    pub signed_out: &'a BTreeSet<Login>,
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

/// What an operator's step names of the binding that it asks for.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Named<'a> {
    pub account: Option<&'a str>,
    pub model: Option<&'a str>,
    /// The host that is owed a round end does not answer, so another is taken.
    pub over: bool,
}

impl Named<'_> {
    fn takes(&self, login: &str, model: &str) -> bool {
        self.account.is_none_or(|a| a == login) && self.model.is_none_or(|m| m == model)
    }
}

#[derive(Debug)]
struct Candidate {
    binding: Binding,
    // What stands against it, and an operator's step sets aside.
    aside: Vec<String>,
    continuity: u8,
    order: usize,
    used: f64,
    host_rank: (bool, bool, usize),
}

/// An account that the pick passes over.
struct Passed {
    // What it would have been, if all that stands against it can end.
    binding: Option<Box<Binding>>,
    why: Refusal,
}

impl From<Refusal> for Passed {
    fn from(why: Refusal) -> Self {
        Self { binding: None, why }
    }
}

#[derive(Default)]
struct Landing {
    landed: BTreeSet<Task>,
    // Rule 4 diagnostics only: what holds each other task up. The score is
    // always the number landed.
    waits: Vec<(Task, Refusal)>,
}

struct Reviews {
    class: Complexity,
    writers: BTreeSet<String>,
    stages: Vec<Worker>,
    conflict: Option<Refusal>,
}

struct Claim {
    waiting: bool,
    stage: Worker,
    options: Vec<Binding>,
}

#[derive(Debug, Deserialize)]
pub struct Model {
    pub family: String,
}

pub(crate) fn valid_family(f: &str) -> bool {
    f.len() <= 23
        && f.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && f.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

impl Rules {
    /// Where the owner puts this repository's work. The lowest goes first.
    pub(crate) fn priority(&self, repo: &str) -> usize {
        let mut order = self.queue_priority.iter();
        order.position(|r| r == repo).unwrap_or(usize::MAX)
    }

    pub(crate) fn label_hold(&self, repo: &str, labels: &[String]) -> bool {
        match self.lander.hold_labels.get(repo) {
            Some(holds) => holds
                .iter()
                .any(|held| crate::tier::has_label(labels, held)),
            None => ["hold", "freeze"]
                .iter()
                .any(|held| crate::tier::has_label(labels, held)),
        }
    }

    /// Whether a task with these labels starts by rule. It needs a listed
    /// label, and no unlisted one of that label's scope. Without a list for
    /// the repository every task does.
    pub(crate) fn starts(&self, repo: &str, labels: &[String]) -> bool {
        let Some(listed) = self.start_labels.get(repo) else {
            return true;
        };
        let scope = |l: &str| l.split_once(':').map(|(scope, _)| scope.to_owned());
        let (own, other): (Vec<_>, Vec<_>) = labels.iter().partition(|l| listed.contains(l));
        let scopes: BTreeSet<_> = own.iter().filter_map(|l| scope(l)).collect();
        !own.is_empty()
            && !other
                .iter()
                .filter_map(|l| scope(l))
                .any(|s| scopes.contains(&s))
    }

    pub(crate) fn offers<'a>(
        &'a self,
        w: &'a Worker,
        class: Complexity,
    ) -> impl Iterator<Item = &'a Offer> {
        self.offered(w, Some(class))
    }

    /// The role's offers in the mix, for one class or for all.
    fn offered<'a>(
        &'a self,
        w: &'a Worker,
        class: Option<Complexity>,
    ) -> impl Iterator<Item = &'a Offer> {
        self.mix
            .iter()
            .filter(move |row| row.role == w.role && class.is_none_or(|c| row.class == c))
            .flat_map(|row| &row.models)
    }

    /// Why no change of room, usage or holds gives this worker a model. An offer
    /// without an account is none.
    pub(crate) fn not_in_mix(&self, w: &Worker, class: Option<Complexity>) -> Option<NotInMix> {
        let refused = |class| {
            Some(NotInMix {
                role: w.role.clone(),
                class,
            })
        };
        let lacks = |class| self.offered(w, class).all(|o| o.accounts.is_empty());
        if lacks(None) {
            return refused(None);
        }
        let class = class?;
        if lacks(Some(class)) {
            return refused(Some(class));
        }
        None
    }

    /// Whether usage lets this model take work on this account now, and its
    /// login is signed in.
    pub(crate) fn usable(
        &self,
        o: &Offered,
        usage: &[UsageRecord],
        out: &BTreeSet<Login>,
        now: Time,
    ) -> bool {
        self.accounts.get(&o.account).is_some_and(|account| {
            !account.signed_out(&o.account, out)
                && self
                    .against(&o.account, account, &o.model, usage, now)
                    .is_ok()
        })
    }

    /// What the mix offers and usage or a sign-out holds back now, for any
    /// role: a task also waits for the accounts of its reviews.
    pub(crate) fn spent(
        &self,
        usage: &[UsageRecord],
        out: &BTreeSet<Login>,
        now: Time,
    ) -> BTreeSet<Offered> {
        self.spent_for(|_| true, usage, out, now)
    }

    /// The same for these roles.
    pub(crate) fn spent_for(
        &self,
        role: impl Fn(&str) -> bool,
        usage: &[UsageRecord],
        out: &BTreeSet<Login>,
        now: Time,
    ) -> BTreeSet<Offered> {
        let rows = self.mix.iter().filter(|row| role(&row.role));
        let offers = rows.flat_map(|row| &row.models);
        offers
            .flat_map(|offer| {
                offer.accounts.iter().map(move |account| Offered {
                    account: account.clone(),
                    model: offer.model.clone(),
                })
            })
            .filter(|o| !self.usable(o, usage, out, now))
            .collect()
    }

    pub(crate) fn family(&self, model: &str) -> Result<&str, Refusal> {
        self.models
            .get(model)
            .map(|row| row.family.as_str())
            .filter(|s| valid_family(s))
            .ok_or_else(|| Refusal::wrong(format!("unknown family for {model}")))
    }
}

impl Pool<'_> {
    fn implementor_family(&self, binding: &Binding) -> Result<&str, Refusal> {
        let model = binding.model.as_deref();
        self.rules
            .family(model.ok_or_else(|| Refusal::wrong("missing implementor model"))?)
    }

    /// The families that wrote, a control seat's too, as the turns show.
    fn actual_writers(&self, task: &Task) -> BTreeSet<String> {
        let work = self.snapshot.tasks.get(task);
        work.map(|w| w.writers.clone()).unwrap_or_default()
    }

    fn writers(&self, task: &Task) -> Result<BTreeSet<String>, Refusal> {
        let mut writers = self.actual_writers(task);
        for binding in self.snapshot.bindings(&task.worker("impl")) {
            writers.insert(self.implementor_family(binding)?.into());
        }
        Ok(writers)
    }

    /// The family of this model if it wrote the change and the review policy does
    /// not let it count in the worker's role. A row of the mix for a role that no stage
    /// has holds the change up only where no stage takes such a reviewer.
    fn barred<'a>(
        &'a self,
        w: &Worker,
        class: Complexity,
        writers: &BTreeSet<String>,
        model: &str,
    ) -> Result<Option<&'a str>, Refusal> {
        let family = self.rules.family(model)?;
        if !review(&w.role) || !writers.contains(family) {
            return Ok(None);
        }
        let Some(policy) = &self.rules.review else {
            return Ok(Some(family));
        };
        let unknown = || Fact::Unknown("not known yet".into());
        let risk = self.snapshot.tasks.get(&w.task).and_then(|t| t.risk);
        let change = Change {
            labels: self.snapshot.labels.get(&w.task).cloned(),
            repo: Fact::Known(w.task.repo.clone()),
            authors: Fact::Known(writers.iter().cloned().collect()),
            contributors: unknown(),
            signers: unknown(),
            class: Fact::Known(class.text()),
            risk: risk.map_or_else(
                || Fact::Unknown("no risk label".into()),
                |r| Fact::Known(r.text()),
            ),
            last_finding: Fact::Unknown("not known yet".into()),
        };
        let rules = possible(policy, &change, &Tuning::default());
        let counts = !rules.is_empty()
            && policy
                .writers_in_role(&rules, &w.role, family, model)
                .unwrap_or_else(|| rules.iter().all(|r| r.takes_writers()));
        Ok((!counts).then_some(family))
    }

    /// Resolve eligibility before preference, including the role9 check from
    /// bridge/completion.rs. A refused candidate cannot win by its rank.
    fn pick(
        &self,
        w: &Worker,
        class: Complexity,
        counts: &Counts,
        own: &Counts,
        writers: &BTreeSet<String>,
    ) -> Result<Vec<Binding>, Refusal> {
        let request = Request::Bind;
        let (found, passed) =
            self.candidates(w, class, request, counts, own, writers, None, None)?;
        if found.is_empty() {
            return Err(Self::none_left(w, class, None, passed));
        }
        Ok(found.into_iter().map(|c| c.binding).collect())
    }

    /// The refusals that count. A family that wrote the change is a cause only
    /// where no account of another one is there, whatever stands against that.
    fn in_choice(passed: Vec<Passed>, other: bool) -> impl Iterator<Item = Refusal> {
        let other = other || passed.iter().any(|p| p.binding.is_some());
        let barred = |p: &Passed| p.binding.is_none() && p.why.cause == Some(Cause::Family);
        passed
            .into_iter()
            .filter(move |p| !(other && barred(p)))
            .map(|p| p.why)
    }

    /// The refusal where every account is passed over. One of them is enough,
    /// so the cause is that of the one which can come back first.
    fn none_left(
        w: &Worker,
        class: Complexity,
        named: Option<Named<'_>>,
        passed: Vec<Passed>,
    ) -> Refusal {
        let mut texts: BTreeSet<_> = passed.iter().map(|p| p.why.why.clone()).collect();
        let refusal = match cause::any(Self::in_choice(passed, false)) {
            Some(first) => first.told(|why| {
                texts.remove(&why);
                std::iter::once(why)
                    .chain(texts)
                    .collect::<Vec<_>>()
                    .join(", ")
            }),
            None => Refusal::wrong(match named {
                Some(Named {
                    account: Some(account),
                    model,
                    ..
                }) => {
                    let model = model.unwrap_or("model for this class");
                    format!("the mix gives no {model} on {account}")
                }
                _ => "no mix".to_owned(),
            }),
        };
        refusal.told(|why| format!("{} {class:?}: {why}", w.role))
    }

    /// The candidates in order, and the accounts passed over. `own` are the
    /// places that no end of another task frees ([`Self::kept`]). For an
    /// operator's step a hold, a limit and the usage are no refusal: the ones
    /// with the fewest of them go first.
    #[allow(clippy::too_many_arguments)]
    fn candidates(
        &self,
        w: &Worker,
        class: Complexity,
        request: Request,
        counts: &Counts,
        own: &Counts,
        writers: &BTreeSet<String>,
        required_host: Option<&str>,
        named: Option<Named<'_>>,
    ) -> Result<(Vec<Candidate>, Vec<Passed>), Refusal> {
        let history = self.snapshot.workers.get(w);
        if history.is_some_and(|h| h.cleared && !h.again) {
            return Err(Refusal::plain("worker cleared"));
        }
        let number = history
            .map_or(0, |h| h.last_number)
            .checked_add(1)
            .ok_or_else(|| Refusal::wrong("no next binding number"))?;
        // One of an earlier lifetime gives the next number and nothing else.
        let history = history.filter(|h| !h.cleared);
        let last = history.and_then(|h| h.current.as_ref());
        if request != Request::Bind && last.is_none() {
            return Err(Refusal::plain("no previous binding"));
        }
        let owed = history.and_then(|h| h.owed.as_deref());
        let owed = owed.filter(|_| !named.is_some_and(|n| n.over));
        let permitted =
            |host: &str| owed.is_none_or(|h| h == host) && required_host.is_none_or(|h| h == host);
        let load = |host: &str| counts.hosts.get(host).copied().unwrap_or_default();
        if w.role == "pin" {
            let hosts = self.rules.accounts.values().map(|a| &a.host);
            let hosts: Vec<_> = hosts.filter(|h| permitted(h)).collect();
            let cause = if hosts.is_empty() {
                Cause::Wrong
            } else {
                Cause::Hold
            };
            let host = hosts
                .into_iter()
                .filter(|h| !self.rules.dispatch_hold.covers(w, h, None))
                .min_by_key(|h| (load(h), *h))
                .ok_or_else(|| Refusal::new(cause, "no host for pin"))?;
            let only = Candidate {
                binding: Binding {
                    number,
                    host: host.clone(),
                    account: None,
                    model: None,
                    effort: None,
                },
                aside: Vec::new(),
                continuity: 0,
                order: 0,
                used: 0.0,
                host_rank: Default::default(),
            };
            return Ok((vec![only], Vec::new()));
        }
        let mut eligible = Vec::new();
        let mut passed = Vec::new();
        // A model that the operator names needs no offer for the class.
        let class_alone = named.is_none_or(|n| n.model.is_none()).then_some(class);
        for (order, offer) in self.rules.offered(w, class_alone).enumerate() {
            let model = &offer.model;
            for login in &offer.accounts {
                if named.is_some_and(|n| !n.takes(login, model)) {
                    continue;
                }
                let candidate = || -> Result<Candidate, Passed> {
                    let account = self.rules.accounts.get(login);
                    let account = account.ok_or_else(|| Refusal::wrong("unknown account"))?;
                    let host = &account.host;
                    // First what leaves the account out of the choice. It is
                    // no cause that the task waits for.
                    if !permitted(host) {
                        let host = owed.or(required_host).unwrap_or_default();
                        return Err(Refusal::plain(format!("host required: {host}")).into());
                    }
                    let mut continuity = 0;
                    if let Some(old) = last {
                        if request == Request::Bind
                            && (old.account.as_ref() != Some(login)
                                || old.model.as_ref() != Some(model)
                                || old.effort != offer.effort)
                        {
                            return Err(Refusal::plain("worker already bound elsewhere").into());
                        }
                        if request == Request::Failover {
                            if old.host == *host && old.account.as_ref() == Some(login) {
                                return Err(Refusal::plain("spent binding").into());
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
                    if let Some(family) = self.barred(w, class, writers, model)? {
                        let why = format!("family {family} wrote the change");
                        return Err(Refusal::new(Cause::Family, why).into());
                    }
                    // Then what can end. All of it must.
                    let holds = &self.rules.dispatch_hold;
                    let holds: Vec<_> = holds.over(&w.role, Some(w), host, Some(login)).collect();
                    let standing = self.standing(&holds, login, account, model, counts, own);
                    let against = standing.refusals();
                    let used = standing.used;
                    let familiar = of_task(&self.snapshot.workers, &w.task)
                        .any(|(_, h)| h.hosts.contains(host));
                    let host_rank = (
                        !familiar,
                        !last.is_some_and(|b| b.host == *host),
                        load(host),
                    );
                    let binding = Binding {
                        host: host.clone(),
                        model: Some(model.clone()),
                        effort: offer.effort.clone(),
                        account: Some(login.clone()),
                        number: if request == Request::Bind {
                            last.map_or(number, |b| b.number)
                        } else {
                            number
                        },
                    };
                    let mut aside = Vec::new();
                    // No turn starts there until a person signs in, so an
                    // operator's step cannot set that aside.
                    if named.is_some() && !standing.is_signed_out() {
                        aside.extend(against.iter().map(|why| format!("{login}: {why}")));
                    } else if let Some(mut why) = cause::all_told(against) {
                        let mut held = BTreeSet::new();
                        if account.workers.is_some_and(|l| counts.account(login) >= l)
                            && let Some(workers) = counts.account_holders(login)
                        {
                            held.extend(workers.iter().cloned());
                        }
                        if account
                            .models
                            .get(model)
                            .is_some_and(|l| counts.model(login, model) >= l.workers)
                            && let Some(workers) = counts.model_holders(login, model)
                        {
                            held.extend(workers.iter().cloned());
                        }
                        let holders = Self::format_holders(&held, &w.task);
                        if !holders.is_empty() {
                            why = why.told(|why| format!("{why} (held for {holders})"));
                        }
                        let binding = Some(Box::new(binding));
                        return Err(Passed { binding, why });
                    }
                    Ok(Candidate {
                        binding,
                        aside,
                        continuity,
                        order,
                        used,
                        host_rank,
                    })
                };
                match candidate() {
                    Ok(c) => eligible.push(c),
                    Err(Passed { binding, why }) => passed.push(Passed {
                        binding,
                        why: why.told(|why| format!("{login}: {why}")),
                    }),
                }
            }
        }
        eligible.sort_by(|a, b| {
            (a.aside.len(), a.continuity, a.order)
                .cmp(&(b.aside.len(), b.continuity, b.order))
                .then_with(|| a.used.total_cmp(&b.used))
                .then_with(|| {
                    (a.host_rank, &a.binding.host, &a.binding.account).cmp(&(
                        b.host_rank,
                        &b.binding.host,
                        &b.binding.account,
                    ))
                })
        });
        Ok((eligible, passed))
    }

    /// The binding that an operator's step asks for, and what it sets aside.
    /// Of several, take the one with the least against it.
    pub(crate) fn step(
        &self,
        w: &Worker,
        class: Complexity,
        named: Named<'_>,
    ) -> Result<(Recommendation, Vec<String>), String> {
        let s = self.snapshot;
        if s.ended(&w.task) {
            return Err("task ended".into());
        }
        if s.pending.contains_key(w) {
            return Err("binding pending".into());
        }
        let history = s.workers.get(w).filter(|h| !h.cleared);
        let current = history.and_then(|h| h.current.as_ref());
        let request = if current.is_some() {
            Request::Rebind
        } else {
            Request::Bind
        };
        let mut active = s.in_hand();
        let mut aside = Vec::new();
        if current.is_none() {
            let full = self.check_admission(&w.task, &active).err();
            aside.extend(full.map(String::from));
        }
        if current.is_none() || s.worked(&w.task) {
            active.insert(w.task.clone());
        }
        let active = self.snapshot.keeping(active, &w.task);
        let counts = self.counts(Some(w), &BTreeSet::new());
        let own = self.kept(&w.task, w, None);
        let none = BTreeSet::new();
        let (mut options, passed) =
            self.candidates(w, class, request, &counts, &own, &none, None, Some(named))?;
        if options.is_empty() {
            return Err(Self::none_left(w, class, Some(named), passed).into());
        }
        for option in &mut options {
            let plan = if current.is_none() {
                self.can_start(&active, w, class, &option.binding).err()
            } else {
                self.can_land_all(&active, w, class, Some(&option.binding))
                    .err()
            };
            option.aside.extend(plan.map(String::from));
        }
        // A host whose bridge does not answer comes last here too: the task
        // would hold a place until it does.
        options.sort_by_key(|c| {
            let silent = s.silent.contains(&c.binding.host) && Some(&c.binding) != current;
            (silent, c.aside.len())
        });
        let Candidate {
            binding,
            aside: own,
            ..
        } = options.swap_remove(0);
        aside.extend(own);
        let reason = format!(
            "{} {class:?}: {} on {} at {}",
            w.role,
            binding.model.as_deref().unwrap_or_default(),
            binding.account.as_deref().unwrap_or_default(),
            binding.host
        );
        Ok((Recommendation { binding, reason }, aside))
    }

    /// A stage constrains the existing pool, never expands it. A worker
    /// keeps its current binding when it still fits the selected stage.
    pub(crate) fn pick_reviewer(
        &self,
        w: &Worker,
        class: Complexity,
        eligible: impl FnMut(&Binding) -> Result<(), String>,
    ) -> Result<Binding, Refusal> {
        let mut ignored = BTreeMap::new();
        let mut allowance_wait = false;
        self.pick_reviewer_waiting(w, class, &mut ignored, &mut allowance_wait, eligible)
    }

    /// Like `pick_reviewer`, and on refusal records all policy-eligible offers
    /// of the stage (keyed by worker role) and whether any of them was held
    /// back for an allowance.
    pub(crate) fn pick_reviewer_waiting(
        &self,
        w: &Worker,
        class: Complexity,
        waiting: &mut BTreeMap<String, BTreeSet<Offered>>,
        allowance_wait: &mut bool,
        mut eligible: impl FnMut(&Binding) -> Result<(), String>,
    ) -> Result<Binding, Refusal> {
        let current = self
            .snapshot
            .workers
            .get(w)
            .filter(|h| !h.cleared)
            .and_then(|h| h.current.as_ref());
        let request = if current.is_some() {
            Request::Rebind
        } else {
            Request::Bind
        };
        let kept = |b: Binding| match current {
            Some(old) if old.model == b.model && old.account == b.account && old.host == b.host => {
                old.clone()
            }
            _ => b,
        };
        // Where the binding in force has not the effort that the stage needs, the
        // same account can still offer it, under a new binding.
        let mut fitting = |b: Binding| {
            let old = kept(b.clone());
            match eligible(&old) {
                Err(_) if b.effort.is_some() && b.effort != old.effort => eligible(&b).map(|()| b),
                fits => fits.map(|()| old),
            }
        };
        let mut local_allowance = false;
        let mut stage_eligible = BTreeSet::new();
        let result = self
            .recommend_filtered(w, class, request, None, |options, passed| {
                let mut skipped = BTreeSet::new();
                let mut fits = Vec::new();
                for b in options {
                    match fitting(b) {
                        Ok(b) => {
                            if let (Some(account), Some(model)) = (&b.account, &b.model) {
                                stage_eligible.insert(Offered {
                                    account: account.clone(),
                                    model: model.clone(),
                                });
                            }
                            fits.push(b);
                        }
                        Err(why) => {
                            skipped.insert(why);
                        }
                    }
                }
                // What ends on an account that the stage does not take is no help.
                for p in passed.iter_mut() {
                    let Some(b) = p.binding.as_deref().cloned() else {
                        continue;
                    };
                    match fitting(b) {
                        Ok(b) => {
                            if p.why.word() == Some(crate::For::Allowance) {
                                local_allowance = true;
                            }
                            if let (Some(account), Some(model)) = (b.account, b.model) {
                                stage_eligible.insert(Offered { account, model });
                            }
                        }
                        Err(why) => {
                            p.why = Refusal::plain(format!("{}, {why}", p.why));
                        }
                    }
                }
                let time = self.now.format("%H:%M").to_string();
                let preferred: Vec<_> = self
                    .rules
                    .fleet
                    .prefer
                    .iter()
                    .filter(|p| {
                        p.class.is_none_or(|c| c == class)
                            && p.work
                                .as_deref()
                                .and_then(|s| s.strip_prefix("review:"))
                                .is_some_and(|s| {
                                    matches!(s.trim(), "" | "*") || s.trim() == w.task.repo
                                })
                            && p.hours.as_deref().is_none_or(|h| {
                                h.split_once('-').is_some_and(|(a, b)| {
                                    let t = time.as_str();
                                    if a <= b {
                                        a <= t && t < b
                                    } else {
                                        a <= t || t < b
                                    }
                                })
                            })
                    })
                    .flat_map(|p| &p.models)
                    .collect();
                fits.sort_by_key(|b| {
                    (
                        Some(b) != current,
                        preferred
                            .iter()
                            .position(|m| Some(*m) == b.model.as_ref())
                            .unwrap_or(usize::MAX),
                    )
                });
                if fits.is_empty() {
                    passed.extend(
                        skipped
                            .into_iter()
                            .map(|why| Passed::from(Refusal::plain(why))),
                    );
                }
                fits
            })
            .map(|r| r.binding);
        if result.is_err() && !stage_eligible.is_empty() {
            *allowance_wait |= local_allowance;
            let offers = waiting.entry(w.role.clone()).or_default();
            offers.extend(stage_eligible);
        }
        result
    }

    pub fn recommend(
        &self,
        w: &Worker,
        class: Complexity,
        request: Request,
        host: Option<&str>,
    ) -> Result<Recommendation, Refusal> {
        self.recommend_filtered(w, class, request, host, |options, _| options)
    }

    pub(crate) fn recommend_admission(
        &self,
        w: &Worker,
        class: Complexity,
        refused: impl Fn(&Binding) -> bool,
    ) -> Result<Recommendation, Refusal> {
        self.recommend_filtered(w, class, Request::Bind, None, |mut options, passed| {
            options.retain(|binding| {
                if !refused(binding) {
                    return true;
                }
                let model = binding.model.as_deref().unwrap_or_default();
                let account = binding.account.as_deref().unwrap_or_default();
                let effort = binding
                    .effort
                    .as_ref()
                    .map_or_else(String::new, |effort| format!(" at effort {effort}"));
                passed.push(
                    Refusal::plain(format!("bridge refused {model}{effort} on {account}")).into(),
                );
                false
            });
            options
        })
    }

    fn recommend_filtered(
        &self,
        w: &Worker,
        class: Complexity,
        request: Request,
        host: Option<&str>,
        filter: impl FnOnce(Vec<Binding>, &mut Vec<Passed>) -> Vec<Binding>,
    ) -> Result<Recommendation, Refusal> {
        let s = self.snapshot;
        if s.ended(&w.task) {
            return Err(Refusal::plain("task ended"));
        }
        if s.pending.contains_key(w) {
            return Err(Refusal::plain("binding pending"));
        }
        // The bridge would refuse it. Its word that the worker is cleared tries
        // the task again.
        if s.workers.get(w).is_some_and(|h| h.set_aside) {
            return Err(Refusal::plain(NOT_CLEARED));
        }
        if request != Request::Failover && w.helper() && s.ask_open(w) {
            return Err(Refusal::plain("earlier ask open"));
        }
        let mut active = s.in_hand();
        let start = w.role == "impl" && request == Request::Bind;
        let mut admission = None;
        if start {
            admission = self.check_admission(&w.task, &active).err();
            if let Some(why) =
                admission.take_if(|why| why.cause.is_none() || why.cause == Some(Cause::Pause))
            {
                return Err(why);
            }
        }
        if start || s.worked(&w.task) {
            active.insert(w.task.clone());
        }
        let active = self.snapshot.keeping(active, &w.task);
        let choice = self.choose(w, class, request, host, &active, filter);
        let Some(full) = admission else {
            return choice;
        };
        // It needs the place and a worker. Something wrong with the second
        // must not look like a wait for the first.
        Err(match choice {
            Ok(_) => full,
            Err(why) => full.and(why),
        })
    }

    /// Whether a rule about places, holds or the pause can turn this refusal of a new
    /// implementor into a start or a wait. With the task admitted nothing else may stand
    /// in its way, such as a mix with no model. A spent account does not: once the pause
    /// ends, the task has to be listed for the allowance. A refusal with no cause ends
    /// with an event of the task itself.
    pub(crate) fn rule_frees(&self, w: &Worker, class: Complexity, refused: &Refusal) -> bool {
        if refused.cause.is_none() {
            return false;
        }
        let mut active = self.snapshot.in_hand();
        active.insert(w.task.clone());
        let active = self.snapshot.keeping(active, &w.task);
        match self.choose(w, class, Request::Bind, None, &active, |options, _| options) {
            Ok(_) => true,
            Err(why) => why.wait().is_some() || why.cause == Some(Cause::Hold),
        }
    }

    /// Of the accounts that the pick offers, the one that lets most tasks land.
    fn choose(
        &self,
        w: &Worker,
        class: Complexity,
        request: Request,
        host: Option<&str>,
        active: &BTreeSet<Task>,
        filter: impl FnOnce(Vec<Binding>, &mut Vec<Passed>) -> Vec<Binding>,
    ) -> Result<Recommendation, Refusal> {
        let s = self.snapshot;
        let start = w.role == "impl" && request == Request::Bind;
        let counts = self.counts(Some(w), &BTreeSet::new());
        let writers = if review(&w.role) {
            self.writers(&w.task)?
        } else {
            BTreeSet::new()
        };
        // Rules 1 and 4. Waiting keeps the current binding, even if spent.
        let fit = if start {
            BTreeSet::new()
        } else {
            self.can_land_all(active, w, class, None)?.landed
        };
        let floor = fit.len();
        let ordered = |why: Refusal| {
            if !start && active.contains(&w.task) && !fit.contains(&w.task) {
                why.told(|why| format!("no landing order: {why}"))
            } else {
                why
            }
        };
        let own = self.kept(&w.task, w, None);
        let (found, mut passed) = self
            .candidates(w, class, request, &counts, &own, &writers, host, None)
            .map_err(ordered)?;
        let found = found.into_iter().map(|c| c.binding).collect();
        let eligible = filter(found, &mut passed);
        // A host whose bridge does not answer takes no new task, which would
        // hold a place for nothing. A task in hand has its place, so there such
        // a host only comes last. The binding in force needs no bind.
        let current = s.workers.get(w).filter(|h| !h.cleared);
        let current = current.and_then(|h| h.current.as_ref());
        let (silent, mut answers): (Vec<_>, Vec<_>) = eligible
            .into_iter()
            .partition(|b| s.silent.contains(&b.host) && Some(b) != current);
        if start {
            passed.extend(silent.into_iter().map(|b| {
                let login = b.account.as_deref().unwrap_or_default();
                let why = crate::standing::no_answer(&b.host);
                Passed {
                    why: why.told(|why| format!("{login}: {why}")),
                    binding: Some(Box::new(b)),
                }
            }));
        } else {
            answers.extend(silent);
        }
        let eligible = answers;
        let waiting_claims = if start {
            Vec::new()
        } else {
            Self::waiting_claims(self.fit_claims(active, w, &counts))
        };
        let mut best = None;
        let mut refused = Vec::new();
        for binding in eligible {
            if start {
                match self.can_start(active, w, class, &binding) {
                    Ok(()) => {
                        best = Some((active.len(), 0, binding));
                        break;
                    }
                    Err(why) => {
                        refused.push(why);
                        continue;
                    }
                }
            }
            let after = match self.can_land_all(active, w, class, Some(&binding)) {
                Ok(plan) => plan,
                Err(why) => {
                    refused.push(why);
                    continue;
                }
            };
            let score = after.landed.len();
            if score < floor {
                // Only what this pick would hold up is a cause.
                let lost = after
                    .waits
                    .into_iter()
                    .filter(|(task, _)| fit.contains(task));
                let lost = cause::all(lost.map(|(_, why)| why));
                let why = lost.expect("a task that no longer lands");
                refused.push(why.told(|why| {
                    format!(
                        "no landing order: only {score} of {} tasks could land, down from {floor}: {why}",
                        active.len()
                    )
                }));
                continue;
            }
            let displaced =
                self.displaced_waiting(active, w, class, &binding, &counts, &waiting_claims);
            // Rules 2–5. Take even a tie with waiting. Prefer the highest
            // landing count, then fewer displaced waiting claims of older
            // tasks, then preference order.
            let better = best
                .as_ref()
                .is_none_or(|(n, d, _)| (score, Reverse(displaced)) > (*n, Reverse(*d)));
            if better {
                best = Some((score, displaced, binding));
                if score == active.len() && displaced == 0 {
                    break;
                }
            }
        }
        if let Some((_, _, binding)) = best {
            let reason = match (&binding.account, &binding.model) {
                (Some(login), Some(model)) => format!(
                    "{} {class:?}: {model} on {login} at {} has room",
                    w.role, binding.host
                ),
                _ => format!("pin: least loaded host {}", binding.host),
            };
            return Ok(Recommendation { binding, reason });
        }
        // An author that comes back helps only if the reviews can follow it.
        if start {
            for p in &mut passed {
                if let Some(binding) = p.binding.as_deref()
                    && let Err(why) = self.can_start(active, w, class, binding)
                {
                    p.why = cause::all([p.why.clone(), why]).expect("two refusals");
                }
            }
        }
        if refused.is_empty() {
            let why = Self::none_left(w, class, None, passed);
            if review(&w.role)
                && matches!(why.word(), Some(crate::For::Allowance | crate::For::Family))
            {
                return Err(why.told(|why| format!("{}#{} {why}", w.task.repo, w.task.issue)));
            }
            return Err(ordered(why));
        }
        let refused = refused.into_iter().chain(Self::in_choice(passed, true));
        Err(cause::any(refused).expect("all candidates refused"))
    }

    // Account for the proposed worker and keep every other binding fixed.
    fn reviews(
        &self,
        task: &Task,
        class: Complexity,
        worker: &Worker,
        replacement: Option<&Binding>,
    ) -> Result<Reviews, Refusal> {
        let s = self.snapshot;
        let author = replacement
            .filter(|_| task == &worker.task && worker.role == "impl")
            .map(|b| self.implementor_family(b))
            .transpose()?;
        // Replace the prospective implementor. Actual writers survive a handover.
        let mut writers = if author.is_some() {
            self.actual_writers(task)
        } else {
            self.writers(task)?
        };
        let new_family = author.is_some_and(|family| writers.insert(family.into()));
        // Independence includes pending handovers and reviewers that
        // are still bound even though the new mix dropped their role.
        let bound = of_task(&s.workers, task).map(|(w, _)| w);
        let current = bound
            .chain(of_task(&s.pending, task).map(|(w, _)| w))
            .filter(|w| review(&w.role) && s.bindings(w).next().is_some())
            .map(|w| &w.role);
        let roles: BTreeSet<_> = self
            .rules
            .mix
            .iter()
            .filter(|r| review(&r.role) && r.class == class)
            .map(|r| &r.role)
            .chain(current)
            .collect();
        let mut stages = Vec::new();
        let mut conflict = None;
        for role in roles {
            let w = task.worker(role);
            if replacement.is_some() && w == *worker {
                continue; // pick already checked this reviewer.
            }
            let mut bound = false;
            for b in s.bindings(&w) {
                bound = true;
                let model = b.model.as_deref();
                let model = model.ok_or_else(|| Refusal::wrong("missing review model"))?;
                if let Some(family) = self.barred(&w, class, &writers, model)? {
                    let why = format!("{role}: {model} no longer independent");
                    let why = Refusal::new(Cause::Family, why);
                    // A new author may never invalidate a bound review. A
                    // pre-existing conflict can be repaired by a handover.
                    if author == Some(family) {
                        return Err(why);
                    }
                    conflict = Some(why);
                }
            }
            if !bound {
                stages.push(w);
            }
        }
        stages.sort_by_key(Worker::priority);
        // Workflow 12 requires an independent account for every unbound
        // stage even when temporary limits leave the landing count unchanged.
        if new_family {
            for stage in &stages {
                let independent = self.rules.offers(stage, class).any(|offer| {
                    self.barred(stage, class, &writers, &offer.model)
                        .is_ok_and(|family| family.is_none())
                        && offer
                            .accounts
                            .iter()
                            .any(|a| self.rules.accounts.contains_key(a))
                });
                if !independent {
                    let why = format!(
                        "{}#{} {} needs an independent family outside {:?} with an account",
                        task.repo, task.issue, stage.role, writers
                    );
                    return Err(Refusal::new(Cause::Family, why));
                }
            }
        }
        Ok(Reviews {
            class,
            writers,
            stages,
            conflict,
        })
    }

    fn reserve_reviews(
        &self,
        reviews: &Reviews,
        counts: &Counts,
        own: &Counts,
        room: &mut crate::cap::Room,
    ) -> Result<(), Refusal> {
        self.reserve_own_reviews(reviews, counts, own, room)
            .map(drop)
    }

    /// Check each unbound review stage of a task on its own and return the
    /// eligible bindings per stage for placement beside older tasks' claims.
    fn reserve_own_reviews(
        &self,
        reviews: &Reviews,
        counts: &Counts,
        own: &Counts,
        room: &mut crate::cap::Room,
    ) -> Result<Vec<(Worker, Vec<Binding>)>, Refusal> {
        if let Some(why) = &reviews.conflict {
            return Err(why.clone());
        }
        // Each stage needs a place, so a later one can hold the task up for
        // longer than the first that has none.
        let mut picked = Vec::new();
        let mut refused = Vec::new();
        for stage in &reviews.stages {
            match self.pick(stage, reviews.class, counts, own, &reviews.writers) {
                Ok(options) => {
                    if room.reserve(self.rules, counts, stage, &options) {
                        picked.push((stage.clone(), options));
                    } else {
                        let why = Refusal::new(Cause::Full, self.shared(counts, &options));
                        refused.push(why.told(|why| {
                            format!(
                                "{}#{} {} needs an independent family outside {:?}: {why}",
                                stage.task.repo, stage.task.issue, stage.role, reviews.writers
                            )
                        }));
                    }
                }
                Err(why) => {
                    refused.push(why.told(|why| {
                        format!(
                            "{}#{} {} needs an independent family outside {:?}: {why}",
                            stage.task.repo, stage.task.issue, stage.role, reviews.writers
                        )
                    }));
                }
            }
        }
        match cause::all(refused) {
            Some(why) => Err(why),
            None => Ok(picked),
        }
    }

    fn format_holders(workers: &BTreeSet<Worker>, own: &Task) -> String {
        workers
            .iter()
            .filter(|w| w.task != *own)
            .map(|w| format!("{}#{} {}", w.task.repo, w.task.issue, w.role))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The stages of other tasks that keep a place, each with how its task stands.
    fn format_claims(&self, stages: &BTreeSet<Worker>, own: &Task) -> String {
        let others = stages.iter().filter(|w| w.task != *own);
        let shown = others.map(|w| {
            let Task { repo, issue } = &w.task;
            let stand = self.snapshot.stands.get(&w.task);
            let stand = stand.map_or_else(String::new, |s| format!(" ({})", s.text()));
            format!("{repo}#{issue} {}{stand}", w.role)
        });
        shown.collect::<Vec<_>>().join(", ")
    }

    fn offered_in(b: &Binding, allowed: &BTreeSet<Offered>) -> bool {
        let (Some(account), Some(model)) = (&b.account, &b.model) else {
            return false;
        };
        let matches = |o: &Offered| o.account == *account && o.model == *model;
        allowed.iter().any(matches)
    }

    /// Place the remaining stages of tasks in hand on accounts open now.
    /// A task with a stage that cannot run holds only its existing bindings.
    fn fit_claims(&self, active: &BTreeSet<Task>, worker: &Worker, counts: &Counts) -> Vec<Claim> {
        let mut room = crate::cap::Room::default();
        let mut claims = Vec::new();
        'task: for task in active {
            if *task == worker.task
                || self
                    .snapshot
                    .bindings(&task.worker("impl"))
                    .next()
                    .is_none()
            {
                continue;
            }
            let Some(other_class) = self.snapshot.tasks.get(task).and_then(|w| w.class) else {
                continue;
            };
            let Ok(reviews) = self.reviews(task, other_class, worker, None) else {
                continue;
            };
            if reviews.conflict.is_some() {
                continue;
            }
            let policy = self.snapshot.review_offers.get(task);
            if policy.is_some_and(BTreeMap::is_empty) {
                continue;
            }
            let own = self.kept(task, worker, None);
            let mut task_room = room.clone();
            let mut task_claims = Vec::new();
            for stage in reviews.stages {
                let Ok(mut usable) =
                    self.pick(&stage, reviews.class, counts, &own, &reviews.writers)
                else {
                    continue 'task;
                };
                let recorded = self.snapshot.waiting_for(&stage);
                let allowed_by_policy = policy.and_then(|offers| offers.get(&stage.role));
                usable.retain(|b| {
                    !self.snapshot.silent.contains(&b.host)
                        && recorded.is_none_or(|allowed| Self::offered_in(b, allowed))
                        && allowed_by_policy.is_none_or(|allowed| Self::offered_in(b, allowed))
                });
                if !task_room.reserve(self.rules, counts, &stage, &usable) {
                    continue 'task;
                }
                task_claims.push(Claim {
                    waiting: recorded.is_some(),
                    stage,
                    options: usable,
                });
            }
            room = task_room;
            claims.extend(task_claims);
        }
        claims
    }

    /// Claims to protect against displacement by a subsequent pick: every
    /// waiting claim plus any non-waiting claim that shares an account
    /// (transitively) with one, so joint placements stay intact through reset.
    /// Returns empty when no task has a waiting claim.
    fn waiting_claims(claims: Vec<Claim>) -> Vec<Claim> {
        let mut keep = vec![false; claims.len()];
        let mut accounts = BTreeSet::new();
        for (i, c) in claims.iter().enumerate() {
            if c.waiting {
                keep[i] = true;
                accounts.extend(c.options.iter().filter_map(|b| b.account.clone()));
            }
        }
        if !keep.iter().any(|&k| k) {
            return Vec::new();
        }
        loop {
            let mut grew = false;
            for (i, c) in claims.iter().enumerate() {
                if !keep[i]
                    && c.options
                        .iter()
                        .any(|b| b.account.as_deref().is_some_and(|a| accounts.contains(a)))
                {
                    keep[i] = true;
                    for b in &c.options {
                        if let Some(a) = &b.account {
                            grew |= accounts.insert(a.clone());
                        }
                    }
                }
            }
            if !grew {
                break;
            }
        }
        claims
            .into_iter()
            .zip(keep)
            .filter_map(|(c, k)| k.then_some(c))
            .collect()
    }

    /// How many waiting claims of older active tasks (plus remaining unbound
    /// stages of `worker.task` that would collide with them) `binding` would
    /// displace.
    fn displaced_waiting(
        &self,
        active: &BTreeSet<Task>,
        worker: &Worker,
        class: Complexity,
        binding: &Binding,
        counts_before: &Counts,
        waiting_claims: &[Claim],
    ) -> usize {
        if waiting_claims.is_empty() {
            return 0;
        }
        let mut counts_after = counts_before.clone();
        counts_after.bind_worker(worker, binding);
        let mut shared = crate::cap::Room::default();
        let mut displaced = 0usize;
        for (i, claim) in waiting_claims.iter().enumerate() {
            if shared
                .reserve_claim(self.rules, &counts_after, &claim.stage, i, &claim.options)
                .is_err()
            {
                displaced += 1;
            }
        }
        if active.contains(&worker.task)
            && let Ok(reviews) = self.reviews(&worker.task, class, worker, Some(binding))
        {
            let own = self.kept(&worker.task, worker, Some(binding));
            for stage in &reviews.stages {
                if let Ok(options) =
                    self.pick(stage, reviews.class, &counts_after, &own, &reviews.writers)
                    && shared
                        .reserve_claim(self.rules, &counts_after, stage, 0, &options)
                        .is_err()
                {
                    displaced += 1;
                }
            }
        }
        displaced
    }

    /// Whether a new task can start with `binding`: its own reviews have room,
    /// and neither `binding` nor its reviews take an account slot claimed by an
    /// older active task on an open account.
    fn can_start(
        &self,
        active: &BTreeSet<Task>,
        worker: &Worker,
        class: Complexity,
        binding: &Binding,
    ) -> Result<(), Refusal> {
        let counts_before = self.counts(Some(worker), &BTreeSet::new());
        let mut counts_after = counts_before.clone();
        counts_after.bind_worker(worker, binding);

        // Check this task's own reviews first, so its own limits, usage or
        // family refusal is never masked by another task.
        let (own_reviews, own_stages) = if active.contains(&worker.task) {
            let reviews = self.reviews(&worker.task, class, worker, Some(binding))?;
            let own = self.kept(&worker.task, worker, Some(binding));
            let mut own_room = crate::cap::Room::default();
            let stages = self
                .reserve_own_reviews(&reviews, &counts_after, &own, &mut own_room)
                .map_err(|mut why| {
                    if why.cause == Some(Cause::Full) && !self.fits_alone(&reviews, &own) {
                        why.cause = Some(Cause::Off);
                    }
                    why
                })?;
            (Some(reviews), stages)
        } else {
            (None, Vec::new())
        };

        let fit_before = self.fit_claims(active, worker, &counts_before);
        let mut shared = crate::cap::Room::default();
        let mut displaced = BTreeSet::new();
        for (i, claim) in fit_before.iter().enumerate() {
            if let Err(blockers) =
                shared.reserve_claim(self.rules, &counts_after, &claim.stage, i, &claim.options)
            {
                displaced.insert(claim.stage.clone());
                displaced.extend(blockers);
            }
        }
        if !displaced.is_empty() {
            let login = binding.account.as_deref().unwrap_or_default();
            let holders = self.format_claims(&displaced, &worker.task);
            let why = format!("{} {class:?}: {login} is held for {holders}", worker.role);
            return Err(Refusal::new(Cause::Full, why));
        }

        if let Some(reviews) = &own_reviews {
            let mut own_refused = Vec::new();
            for (stage, options) in &own_stages {
                if let Err(blockers) =
                    shared.reserve_claim(self.rules, &counts_after, stage, 0, options)
                {
                    let holders = self.format_claims(&blockers, &worker.task);
                    let detail = self.shared(&counts_after, options);
                    let why = if holders.is_empty() {
                        format!(
                            "{}#{} {} needs an independent family outside {:?}: {detail}",
                            stage.task.repo, stage.task.issue, stage.role, reviews.writers
                        )
                    } else {
                        format!(
                            "{}#{} {} needs an independent family outside {:?}: held for {holders}: {detail}",
                            stage.task.repo, stage.task.issue, stage.role, reviews.writers
                        )
                    };
                    own_refused.push(Refusal::new(Cause::Full, why));
                }
            }
            if let Some(why) = cause::all(own_refused) {
                return Err(why);
            }
        }
        Ok(())
    }

    /// Each of these accounts has a place, and other reviews need them all.
    fn shared(&self, counts: &Counts, options: &[Binding]) -> String {
        let mut limits = BTreeSet::new();
        for b in options {
            let (Some(login), Some(model)) = (&b.account, &b.model) else {
                continue;
            };
            let row = &self.rules.accounts[login];
            if let Some(limit) = row.workers {
                let taken = counts.account(login);
                limits.insert(format!("{login} has {taken} of {limit} workers"));
            }
            if let Some(limit) = row.models.get(model).map(|l| l.workers) {
                let taken = counts.model(login, model);
                limits.insert(format!("{login} has {taken} of {limit} workers of {model}"));
            }
        }
        let limits: Vec<_> = limits.into_iter().collect();
        format!(
            "no room in limits beside the other reviews: {}",
            limits.join(", ")
        )
    }

    /// The places of the control seats and of this task's own workers, with
    /// `charge` as the binding of this one. The task holds them until it ends
    /// itself.
    fn kept(&self, task: &Task, worker: &Worker, charge: Option<&Binding>) -> Counts {
        let s = self.snapshot;
        let mut counts = self.seats();
        let bound = of_task(&s.workers, task).map(|(w, _)| w);
        let own: BTreeSet<_> = bound
            .chain(of_task(&s.pending, task).map(|(w, _)| w))
            .filter(|w| *w != worker && !w.helper())
            .collect();
        for binding in own.into_iter().filter_map(|w| s.bindings(w).last()) {
            counts.bind(binding);
        }
        if let Some(binding) = charge.filter(|_| *task == worker.task) {
            counts.bind(binding);
        }
        counts
    }

    /// Whether the limits have a place for each stage of this task beside its
    /// own workers and the control seats. If not, no other task's end helps.
    fn fits_alone(&self, reviews: &Reviews, own: &Counts) -> bool {
        let mut room = crate::cap::Room::default();
        reviews.stages.iter().all(|stage| {
            let mut options = Vec::new();
            for offer in self.rules.offers(stage, reviews.class) {
                let barred = self.barred(stage, reviews.class, &reviews.writers, &offer.model);
                if !matches!(barred, Ok(None)) {
                    continue;
                }
                for login in &offer.accounts {
                    if let Some(account) = self.rules.accounts.get(login) {
                        options.push(Binding {
                            number: 0,
                            host: account.host.clone(),
                            account: Some(login.clone()),
                            model: Some(offer.model.clone()),
                            effort: offer.effort.clone(),
                        });
                    }
                }
            }
            room.reserve(self.rules, own, stage, &options)
        })
    }

    // Rules 1–4. Fit each task's remaining stages together. Landing can
    // only release slots, so taking every fit in a pass finds the maximum
    // without searching orders or moving any other bound worker.
    fn can_land_all(
        &self,
        active: &BTreeSet<Task>,
        worker: &Worker,
        class: Complexity,
        replacement: Option<&Binding>,
    ) -> Result<Landing, Refusal> {
        let s = self.snapshot;
        let mut remaining = BTreeMap::new();
        let mut refused = Vec::new();
        for task in active {
            // A class change applies even if the worker has to wait.
            let class = if task == &worker.task {
                Some(class)
            } else {
                s.tasks.get(task).and_then(|w| w.class)
            };
            let reviews = match class {
                Some(class) => self.reviews(task, class, worker, replacement),
                None => {
                    let why = format!("missing class for {}#{}", task.repo, task.issue);
                    Err(Refusal::wrong(why))
                }
            };
            match reviews {
                Ok(reviews) => {
                    remaining.insert(task, reviews);
                }
                Err(why) => refused.push(why),
            }
        }
        if let Some(why) = cause::all(refused) {
            return Err(why);
        }
        // counts excludes the requested worker. An idle helper holds no
        // slot until the ask, including when the binding number is reused.
        let charge = replacement.or_else(|| {
            s.bindings(worker)
                .next()
                .filter(|_| !worker.helper() || s.ask_open(worker))
        });
        // Why a task's reviews have no place. One that the task itself takes
        // never comes free for it.
        let refusal =
            |task: &Task, reviews: &Reviews, counts: &Counts, room: &mut crate::cap::Room| {
                let own = self.kept(task, worker, charge);
                let mut why = self.reserve_reviews(reviews, counts, &own, room).err()?;
                if why.cause == Some(Cause::Full) && !self.fits_alone(reviews, &own) {
                    why.cause = Some(Cause::Off);
                }
                Some(why)
            };
        let mut plan = Landing::default();
        while !remaining.is_empty() {
            let mut counts = self.counts(Some(worker), &plan.landed);
            if let Some(binding) = charge
                && !plan.landed.contains(&worker.task)
            {
                counts.bind(binding);
            }
            let previous = remaining.len();
            plan.waits.clear();
            remaining.retain(|task, reviews| {
                match refusal(task, reviews, &counts, &mut crate::cap::Room::default()) {
                    None => {
                        plan.landed.insert((*task).clone());
                        false
                    }
                    Some(why) => {
                        plan.waits.push(((*task).clone(), why));
                        true
                    }
                }
            });
            if remaining.len() == previous {
                break;
            }
        }
        Ok(plan)
    }
}

impl Worker {
    pub fn seat(&self) -> hgl_ai_kit::Seat {
        hgl_ai_kit::Seat::Worker {
            role: self.role.clone(),
            repo: self.task.repo.clone(),
            issue: self.task.issue,
        }
    }
}

impl Task {
    pub(crate) fn key(&self) -> String {
        let repo = hgl_ai_kit::hub::key_token(&self.repo).expect("valid repository");
        format!("{repo}.{}", self.issue)
    }
}

/// Resolve simultaneous first binds in landing order. A later choice sees
/// each reservation made before it, even while the bridge has yet to answer.
pub fn plan(
    pool: &Pool<'_>,
    mut ready: Vec<(Worker, Complexity)>,
) -> Vec<(Worker, Result<Recommendation, Refusal>)> {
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
