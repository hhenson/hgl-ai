//! A land ask that the lander has yet to answer has no event of its own to
//! try it again (#3407). The asks document lists each such task with the time
//! of its next try. The watcher publishes one decision for it at that time,
//! which the coordinator consumes in EVT order and routes the task by. An
//! ask without an answer holds back the others of its repository until then, so
//! a lander that is down costs the coordinator one wait for a reply for each
//! repository, not one per change.
//!
//! An operator's step whose bind no bridge answered is the same (#3585): it
//! holds a place in N, and a request that came too late has no event. It is
//! listed in a document of its own.
//!
//! A bind that no bridge answered is the same for every other task (#4239).
//! It is listed apart, with the reason. So is a task whose seat document
//! cannot be read (#4394).
//!
//! So is a worker's build or test run that was not run (#3729), and a turn that
//! found its tree in use (#5040). A gate that was not run waits with the land
//! asks (#3908).
use crate::Task;
use anyhow::Result;
use futures::StreamExt;
use hgl_ai_kit::{Check, Hub, HubError, Revision, Time};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// What waits for an answer, and how it is tried again.
pub(crate) struct List {
    pub doc: &'static str,
    pub rule: &'static str,
    /// The reason of each wake.
    why: &'static str,
    pub check: &'static str,
    unanswered: &'static str,
    fix: &'static str,
}

/// Land asks.
pub(crate) const LAND: List = List {
    doc: "doc.coordinator.asks",
    rule: "land-again",
    why: "the land ask is due again",
    check: "land-asks",
    unanswered: "no answer from the lander",
    fix: "check that the lander runs, and its health",
};

/// Steps that the operator or the controller asked for and that are not
/// finished.
pub(crate) const STEP: List = List {
    doc: "doc.coordinator.steps",
    rule: "step-again",
    why: "a step that was asked for is still open, so it is tried again",
    check: "open-steps",
    unanswered: "no answer to a step that was asked for",
    fix: "check that the bridge of the task's worker runs, and its health. If the host is gone: \
          hgl-ai coordinator override step REPO#N assign --account ACCOUNT --over --reason TEXT",
};

/// Binds of tasks and reviews that no bridge answered.
pub(crate) const BIND: List = List {
    doc: "doc.coordinator.binds",
    rule: "bind-again",
    why: "a bridge gave no answer to a bind, so it is tried again",
    check: "open-binds",
    unanswered: "no answer to a bind",
    fix: "check that the named host's bridge runs, and its health. If the host of an implementor \
          is gone: hgl-ai coordinator override step REPO#N assign --account ACCOUNT --over \
          --reason TEXT",
};

/// Workers' builds and test runs that were not run.
pub(crate) const RUN: List = List {
    doc: "doc.coordinator.reruns",
    rule: "run-again",
    why: "a worker's build, test run or turn that was not run is due again",
    check: "run-asks",
    unanswered: "no answer from the builder or the tester",
    fix: "check that the builder and the tester run, and their health",
};

/// Why an ask is tried again, and when.
pub(crate) enum Later {
    /// The lander did not answer. No other ask of the repository goes out before
    /// this time.
    Unanswered(Time),
    /// Another ask had no answer, so this one was not sent.
    Held(Time),
    /// The lander's record has yet to move on.
    Record(Time),
    /// The same request remains eligible once its producer or fold catches up.
    Waiting(Time, String, &'static str),
    /// The lander could not take it for a fault of its own: `failing` if that
    /// was its answer to the try before as well.
    Fault { at: Time, failing: bool },
    /// Its work was not run, and is asked for again then.
    NotRun(Time),
}

impl Later {
    fn at(&self) -> Time {
        match *self {
            Self::Unanswered(at)
            | Self::Held(at)
            | Self::Record(at)
            | Self::Waiting(at, ..)
            | Self::NotRun(at) => at,
            Self::Fault { at, .. } => at,
        }
    }
}

/// The place in [`Asks::quiet`] of a time that an earlier version kept for all
/// repositories. No repository has this name.
const ALL: &str = "";

#[derive(Default, PartialEq, Serialize, Deserialize)]
struct Asks {
    /// No ask of this repository goes out before this time. An earlier version kept one
    /// time for all, in `quiet_until`. Land asks drop it, and reruns still wait for it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    quiet: BTreeMap<String, Time>,
    #[serde(default)]
    asks: Vec<Ask>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Wait {
    cause: String,
    since: Time,
    repeated: bool,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Ask {
    #[serde(flatten)]
    task: Task,
    /// The pool revision from which this step was listed. Older entries
    /// and the other lists have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    step_after: Option<Revision>,
    /// The event that left the ask here. With `at` it names the one wake.
    trigger: u64,
    since: Time,
    at: Time,
    /// The ask waits for a lander that gave no answer.
    unanswered: bool,
    /// The lander could not take it, twice or more in a row.
    #[serde(default)]
    failing: bool,
    /// Nothing runs until then.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    not_run: bool,
    /// Consecutive waits by request ID, independent of which wake is first.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    waits: BTreeMap<String, Wait>,
    /// What gave no answer or prevented completion, for the health check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    /// The host whose bridge gave no answer. New picks pass it over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host: Option<String>,
    /// Consecutive failed route tries for a non-hub error.
    #[serde(default, skip_serializing_if = "is_zero")]
    fault_tries: u32,
    /// The route fault has reached `step_tries`, so its wait record carries `Alarm`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    fault_alarm: bool,
}

impl Ask {
    /// It waits for a failed route to be tried again.
    fn fault(&self) -> bool {
        self.fault_tries > 0
    }

    /// It waits for a seat document that can be read, and for no answer.
    fn unread(&self) -> bool {
        self.step_after.is_none() && !self.unanswered && !self.fault() && self.reason.is_some()
    }
}

impl Asks {
    async fn read(list: &List, hub: &dyn Hub) -> Result<(Self, Option<Revision>)> {
        Ok(match hub.doc_get(list.doc).await? {
            Some(d) if d.is_deleted() => (Self::default(), Some(d.revision)),
            Some(mut d) => {
                let old = d.value.get_mut("quiet_until").map(serde_json::Value::take);
                let mut asks: Self = serde_json::from_value(d.value)?;
                if let Some(old) = old
                    && list.rule == RUN.rule
                    && let Some(until) = serde_json::from_value(old)?
                {
                    asks.quiet.insert(ALL.into(), until);
                }
                (asks, Some(d.revision))
            }
            None => (Self::default(), None),
        })
    }

    fn set(
        &mut self,
        task: &Task,
        trigger: u64,
        pending: &[Later],
        now: Time,
        step_after: Option<Revision>,
    ) -> Option<&mut Ask> {
        let later = pending.iter().min_by_key(|l| l.at());
        let old = self.asks.iter().position(|a| a.task == *task);
        if let Some(pool) = step_after
            && let Some(after) = old.and_then(|i| self.asks[i].step_after)
            && (after > pool || (after == pool && later.is_none()))
        {
            return None;
        }
        let Some(later) = later else {
            if let Some(i) = old {
                self.asks.remove(i);
            }
            return None;
        };
        let (at, unanswered, failing) = match *later {
            Later::Unanswered(at) => {
                self.quiet.insert(task.repo.clone(), at);
                (at, true, false)
            }
            Later::Held(at) => (at, true, false),
            Later::Record(at) | Later::Waiting(at, ..) | Later::NotRun(at) => (at, false, false),
            Later::Fault { at, failing } => (at, false, failing),
        };
        let previous = old.map(|i| &self.asks[i]);
        let since = previous.map_or(now, |a| a.since);
        let mut waits = BTreeMap::new();
        for item in pending {
            if let Later::Waiting(_, request, cause) = item {
                let prior = previous
                    .and_then(|a| a.waits.get(request))
                    .filter(|w| w.cause == *cause);
                waits.insert(
                    request.clone(),
                    Wait {
                        cause: (*cause).to_owned(),
                        since: prior.map_or(now, |w| w.since),
                        repeated: prior.is_some(),
                    },
                );
            }
        }
        let ask = Ask {
            task: task.clone(),
            step_after,
            trigger,
            since,
            at,
            unanswered,
            failing,
            not_run: matches!(later, Later::NotRun(_)),
            waits,
            reason: None,
            host: None,
            fault_tries: 0,
            fault_alarm: false,
        };
        match old {
            Some(i) => {
                self.asks[i] = ask;
                Some(&mut self.asks[i])
            }
            None => {
                self.asks.push(ask);
                self.asks.last_mut()
            }
        }
    }

    /// Publish a wake for each ask whose time has come. Gives the time of the
    /// next one.
    async fn wake(&self, list: &List, hub: &dyn Hub) -> Result<Option<Time>> {
        let now = hub.clock().now();
        let mut next = None;
        for a in &self.asks {
            if a.at > now {
                next = Some(next.map_or(a.at, |at: Time| at.min(a.at)));
                continue;
            }
            // A delivery that comes again lists its task under the same event.
            // The time gives that try a wake of its own.
            let id = format!(
                "{}-{}-{}-{}",
                list.rule,
                a.trigger,
                a.at.timestamp_millis(),
                crate::review::scope(&a.task)
            );
            let why = if a.fault() {
                "a route of the task failed, so the task is tried again"
            } else if a.unread() {
                "a seat document of the task could not be read, so the task is tried again"
            } else {
                list.why
            };
            let why = why.into();
            crate::wake::once(hub, &a.task, id, a.trigger, list.rule, "again", why).await?;
        }
        Ok(next)
    }
}

/// Until when no ask of this list goes out for this repository, if one of its own was
/// left without an answer. Without a repository, one of any holds back all.
pub(crate) async fn quiet(list: &List, hub: &dyn Hub, repo: Option<&str>) -> Result<Option<Time>> {
    let (asks, _) = Asks::read(list, hub).await?;
    let until = match repo {
        Some(repo) => asks.quiet.get(repo).copied(),
        None => asks.quiet.into_values().max(),
    };
    Ok(until.filter(|at| *at > hub.clock().now()))
}

/// Record when this task's ask is tried again, or that none is due.
/// Returns `true` if the retry list document changed.
pub(crate) async fn set(
    list: &List,
    hub: &dyn Hub,
    task: &Task,
    trigger: u64,
    later: Option<Later>,
) -> Result<bool> {
    set_all(list, hub, task, trigger, later.as_slice()).await
}

/// Schedule the earliest wake while retaining every pending request's health.
/// Returns `true` if the retry list document changed.
pub(crate) async fn set_all(
    list: &List,
    hub: &dyn Hub,
    task: &Task,
    trigger: u64,
    pending: &[Later],
) -> Result<bool> {
    let now = hub.clock().now();
    let result = update(list, hub, |asks| {
        let _ = asks.set(task, trigger, pending, now, None);
    })
    .await;
    // Clearing an obsolete wake can wait for repair. The watcher and health
    // check still see the original document. Never lose a required retry or
    // acknowledge a failed hub operation.
    match result {
        Err(e)
            if pending.is_empty()
                && e.downcast_ref::<serde_json::Error>()
                    .is_some_and(serde_json::Error::is_data) =>
        {
            Ok(false)
        }
        other => other,
    }
}

/// A step is listed before its pool save. A completion at revision R
/// can clear only entries listed from before R. Even R itself can be
/// the starting revision of the next step. Recheck on each list conflict.
pub(crate) async fn step(
    hub: &dyn Hub,
    task: &Task,
    pool: Revision,
    trigger: u64,
    later: Option<Later>,
) -> Result<bool> {
    let now = hub.clock().now();
    update(&STEP, hub, |asks| {
        let _ = asks.set(task, trigger, later.as_slice(), now, Some(pool));
    })
    .await
}

/// A timer hit a delivery or storage error. Keep the pool fence and retry
/// without marking a bridge silent.
pub(crate) async fn failed_step(
    hub: &dyn Hub,
    task: &Task,
    pool: Revision,
    trigger: u64,
    at: Time,
    reason: String,
) -> Result<bool> {
    let now = hub.clock().now();
    update(&STEP, hub, |asks| {
        if let Some(ask) = asks.set(task, trigger, &[Later::Record(at)], now, Some(pool)) {
            ask.reason = Some(reason.clone());
        }
    })
    .await
}

/// A bind that has no answer from this host, with the text for the health
/// check. With `asked`, one was just sent: each other bind that waits for the
/// host then waits as long, so that one ask at a time finds out. Returns each
/// task whose entry changed.
pub(crate) async fn unanswered(
    hub: &dyn Hub,
    task: &Task,
    trigger: u64,
    at: Time,
    (host, reason, asked): (&str, &str, bool),
) -> Result<Vec<Task>> {
    let now = hub.clock().now();
    update_changed(&BIND, hub, |asks| {
        let on_host = |a: &&mut Ask| a.host.as_deref() == Some(host);
        let mut at = at;
        if asked {
            for other in asks.asks.iter_mut().filter(on_host) {
                // Its earlier wake can be out already. This one has a new ID.
                (other.at, other.trigger) = (at, trigger);
            }
        } else if let Some(known) = asks.asks.iter_mut().filter(on_host).map(|a| a.at).max() {
            at = known;
        }
        if let Some(ask) = asks.set(task, trigger, &[Later::Unanswered(at)], now, None) {
            ask.reason = Some(reason.to_owned());
            ask.host = Some(host.to_owned());
        }
    })
    .await
}

/// A task with a seat document that cannot be read, with the text for the health
/// check. No event of another task tries it before then.
pub(crate) async fn unread(
    hub: &dyn Hub,
    task: &Task,
    trigger: u64,
    at: Time,
    reason: &str,
) -> Result<bool> {
    let now = hub.clock().now();
    update(&BIND, hub, |asks| {
        if let Some(ask) = asks.set(task, trigger, &[Later::Record(at)], now, None) {
            ask.reason = Some(reason.to_owned());
        }
    })
    .await
}

/// A task whose route failed with a non-hub error, with the one-line text for
/// its wait record and health check. Counts consecutive tries and switches to
/// `Alarm` once `step_tries` tries have failed.
pub(crate) async fn fault(
    hub: &dyn Hub,
    task: &Task,
    trigger: u64,
    at: Time,
    reason: &str,
    step_tries: usize,
) -> Result<bool> {
    let now = hub.clock().now();
    update(&BIND, hub, |asks| {
        let previous = asks
            .asks
            .iter()
            .find(|a| a.task == *task)
            .map_or(0, |a| a.fault_tries);
        let tries = previous.saturating_add(1);
        if let Some(ask) = asks.set(task, trigger, &[Later::Record(at)], now, None) {
            if previous == 0 {
                ask.since = now;
            }
            ask.reason = Some(reason.to_owned());
            ask.fault_tries = tries;
            ask.fault_alarm = tries as usize >= step_tries;
        }
    })
    .await
}

/// Remove a route fault entry for `task` once a route succeeds.
pub(crate) async fn clear_fault(hub: &dyn Hub, task: &Task) -> Result<bool> {
    update(&BIND, hub, |asks| {
        asks.asks.retain(|a| !(a.task == *task && a.fault()));
    })
    .await
}

/// A listed bind has its outcome. Its entry stays for one wake, which offers
/// the room to the tasks that were refused for the host. The others that wait
/// for the host are due as well. Returns each task whose entry changed.
pub(crate) async fn over(hub: &dyn Hub, task: &Task) -> Result<Vec<Task>> {
    let now = hub.clock().now();
    update_changed(&BIND, hub, |asks| {
        let Some(own) = asks.asks.iter_mut().find(|a| a.task == *task) else {
            return;
        };
        if !own.unanswered {
            return;
        }
        (own.unanswered, own.reason, own.at) = (false, None, own.at.min(now));
        let Some(host) = own.host.take() else {
            return;
        };
        for other in &mut asks.asks {
            if other.host.as_ref() == Some(&host) {
                other.at = other.at.min(now);
            }
        }
    })
    .await
}

/// The hosts that gave no answer to a bind, without those of this task's own.
pub(crate) async fn silent_hosts(hub: &dyn Hub, task: Option<&Task>) -> Result<BTreeSet<String>> {
    let (asks, _) = Asks::read(&BIND, hub).await?;
    let others = asks.asks.into_iter().filter(|a| Some(&a.task) != task);
    Ok(others.filter_map(|a| a.host).collect())
}

/// The silent host that this task's entry waits for, if any.
pub(crate) async fn host_of(hub: &dyn Hub, task: &Task) -> Result<Option<String>> {
    let (asks, _) = Asks::read(&BIND, hub).await?;
    Ok(asks
        .asks
        .into_iter()
        .find(|a| a.task == *task)
        .and_then(|a| a.host))
}

/// Whether a first bind of this task on this host is not sent now, since the
/// host is known to be silent. A task that is listed itself can ask.
pub(crate) async fn waits_for_host(hub: &dyn Hub, task: &Task, host: &str) -> Result<bool> {
    let (asks, _) = Asks::read(&BIND, hub).await?;
    let now = hub.clock().now();
    let known = |a: &Ask| a.at > now && a.host.as_deref() == Some(host);
    Ok(asks.asks.iter().all(|a| a.task != *task) && asks.asks.iter().any(known))
}

/// The tasks of this list whose next try is still to come.
pub(crate) async fn held(list: &List, hub: &dyn Hub) -> Result<BTreeSet<Task>> {
    let (asks, _) = Asks::read(list, hub).await?;
    let now = hub.clock().now();
    let held = asks.asks.into_iter().filter(|a| a.at > now);
    Ok(held.map(|a| a.task).collect())
}

/// Which retry list holds an entry for a task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RetryKind {
    Land,
    Step,
    Bind,
    Run,
}

/// Summary of a task's retry list entry, for [`crate::waiting::of`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Retry {
    pub kind: RetryKind,
    pub since: Time,
    pub at: Time,
    pub reason: Option<String>,
    pub host: Option<String>,
    pub unread: bool,
    pub fault: bool,
    pub alarm: bool,
    pub not_run: bool,
    pub unanswered: bool,
    pub failing: bool,
}

/// Snapshot of all entries across the four retry lists, keyed by task.
#[derive(Clone, Debug, Default)]
pub(crate) struct RetryLists {
    entries: BTreeMap<Task, Vec<Retry>>,
}

impl RetryLists {
    /// Read all four retry lists once. Malformed list documents are skipped so
    /// they never block saving a row.
    pub(crate) async fn read(hub: &dyn Hub) -> Result<Self> {
        let lists = [
            (&LAND, RetryKind::Land),
            (&STEP, RetryKind::Step),
            (&BIND, RetryKind::Bind),
            (&RUN, RetryKind::Run),
        ];
        let mut entries: BTreeMap<Task, Vec<Retry>> = BTreeMap::new();
        for (list, kind) in lists {
            let asks = match Asks::read(list, hub).await {
                Ok((asks, _)) => asks,
                Err(e)
                    if e.downcast_ref::<serde_json::Error>()
                        .is_some_and(serde_json::Error::is_data) =>
                {
                    continue;
                }
                Err(e) => return Err(e),
            };
            for ask in asks.asks {
                let unread = ask.unread();
                let fault = ask.fault();
                entries.entry(ask.task).or_default().push(Retry {
                    kind,
                    since: ask.since,
                    at: ask.at,
                    reason: ask.reason,
                    host: ask.host,
                    unread,
                    fault,
                    alarm: ask.fault_alarm,
                    not_run: ask.not_run,
                    unanswered: ask.unanswered,
                    failing: ask.failing,
                });
            }
        }
        Ok(Self { entries })
    }

    /// Earliest future retry entry for `task`, if any. A route fault entry takes
    /// precedence so another retry list cannot mask it.
    pub(crate) fn for_task(&self, task: &Task, now: Time) -> Option<Retry> {
        use chrono::SubsecRound;
        self.entries
            .get(task)?
            .iter()
            .filter(|r| r.at.trunc_subsecs(0) > now)
            .min_by_key(|r| (!r.fault, r.at))
            .cloned()
    }

    /// Whether `task` has any entry in the four retry lists (whose own
    /// watchers wake it).
    pub(crate) fn lists(&self, task: &Task) -> bool {
        self.entries.contains_key(task)
    }
}

/// Whether the list has an entry of this task, and whether it is a route fault.
pub(crate) async fn listed(list: &List, hub: &dyn Hub, task: &Task) -> Result<Option<bool>> {
    let (asks, _) = Asks::read(list, hub).await?;
    Ok(asks.asks.iter().find(|a| a.task == *task).map(Ask::fault))
}

/// Whether the list has an entry of this task.
pub(crate) async fn lists(list: &List, hub: &dyn Hub, task: &Task) -> Result<bool> {
    let (asks, _) = Asks::read(list, hub).await?;
    Ok(asks.asks.iter().any(|a| a.task == *task))
}

/// Keep the last error of an open step after its initial tries.
/// Returns `true` if the retry list document changed.
pub(crate) async fn step_error(hub: &dyn Hub, task: &Task, reason: Option<String>) -> Result<bool> {
    update(&STEP, hub, |asks| {
        if let Some(ask) = asks.asks.iter_mut().find(|a| a.task == *task) {
            ask.unanswered = reason.is_none();
            ask.reason.clone_from(&reason);
        }
    })
    .await
}

fn changed_tasks(before: &Asks, after: &Asks) -> Vec<Task> {
    let mut tasks = BTreeSet::new();
    for a in &after.asks {
        if before.asks.iter().find(|b| b.task == a.task) != Some(a) {
            tasks.insert(a.task.clone());
        }
    }
    for b in &before.asks {
        if !after.asks.iter().any(|a| a.task == b.task) {
            tasks.insert(b.task.clone());
        }
    }
    tasks.into_iter().collect()
}

async fn update(list: &List, hub: &dyn Hub, edit: impl Fn(&mut Asks)) -> Result<bool> {
    Ok(update_with(list, hub, edit).await?.0)
}

async fn update_changed(list: &List, hub: &dyn Hub, edit: impl Fn(&mut Asks)) -> Result<Vec<Task>> {
    Ok(update_with(list, hub, edit).await?.1)
}

async fn update_with(
    list: &List,
    hub: &dyn Hub,
    edit: impl Fn(&mut Asks),
) -> Result<(bool, Vec<Task>)> {
    loop {
        let (before, revision) = Asks::read(list, hub).await?;
        let mut asks = Asks {
            quiet: before.quiet.clone(),
            asks: before.asks.clone(),
        };
        edit(&mut asks);
        if asks == before {
            return Ok((false, Vec::new()));
        }
        let changed = changed_tasks(&before, &asks);
        let now = hub.clock().now();
        asks.quiet.retain(|_, until| *until > now);
        let value = serde_json::to_value(&asks)?;
        let written = match revision {
            Some(r) => hub.doc_update(list.doc, value, r).await,
            None => hub.doc_create(list.doc, value).await,
        };
        match written {
            Ok(_) => return Ok((true, changed)),
            // Another writer moved the list: read it again.
            Err(HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

/// Follow the list's document and wake each ask at its time. As in `wake`, a
/// read follows the opened watch, and a restart resumes from the document.
pub(crate) async fn watch(list: &List, hub: &dyn Hub) -> Result<()> {
    let mut docs = hub.doc_watch(list.doc).await?;
    let clock = hub.clock();
    let (mut asks, _) = Asks::read(list, hub).await?;
    loop {
        let next = asks.wake(list, hub).await?;
        let due = async {
            match next {
                Some(at) => clock.until(at).await,
                None => futures::future::pending().await,
            }
        };
        tokio::select! {
            doc = docs.next() => {
                let Some(doc) = doc else { return Ok(()) };
                let doc = doc?;
                asks = if doc.is_deleted() {
                    Asks::default()
                } else {
                    serde_json::from_value(doc.value)?
                };
            }
            () = due => (),
        }
    }
}

/// The tasks for which nothing runs, each with the time of its next try.
pub(crate) async fn unrun(hub: &dyn Hub) -> Result<Vec<String>> {
    let mut found = Vec::new();
    for list in [&LAND, &RUN] {
        let (asks, _) = Asks::read(list, hub).await?;
        found.extend(asks.asks.iter().filter(|a| a.not_run).map(|a| {
            let Task { repo, issue } = &a.task;
            format!("{repo}#{issue} until {}", a.at.format("%FT%TZ"))
        }));
    }
    Ok(found)
}

/// What waits, for the health check.
pub(crate) async fn check(list: &List, hub: &dyn Hub) -> Check {
    let asks = match Asks::read(list, hub).await {
        Ok((asks, _)) => asks.asks,
        Err(_) => {
            return Check::warn(
                list.check,
                format!("{} cannot be read", list.doc),
                "check the hub and the coordinator's documents",
            );
        }
    };
    let first = |waits: fn(&&Ask) -> bool| {
        let of = || asks.iter().filter(waits);
        let since = of().map(|a| a.since).min()?;
        Some((since, of().map(|a| a.at).min()?, of().count()))
    };
    let mut fix = list.fix;
    let (what, (since, at, n)) = if let Some(found) = first(|a| a.unanswered) {
        (list.unanswered, found)
    } else if let Some(found) = first(|a| a.failing) {
        ("the lander could not take an ask", found)
    } else if let Some((_, at, count)) = first(|a| a.waits.values().any(|w| w.repeated)) {
        let since = asks
            .iter()
            .flat_map(|a| a.waits.values())
            .filter(|w| w.repeated)
            .map(|w| w.since)
            .min()
            .unwrap_or(at);
        ("retry still waiting", (since, at, count))
    } else if let Some(found) = first(|a| a.step_after.is_some() && a.reason.is_some()) {
        fix = "check the step error and the hub";
        ("step failed", found)
    } else if let Some(found) = first(|a| a.unread()) {
        fix = "put the named seat document right";
        ("a seat document cannot be read", found)
    } else if let Some(found) = first(|a| a.fault()) {
        fix = "check the route error and the hub";
        ("a route failed", found)
    } else {
        return Check::ok(list.check, format!("{} to try again", asks.len()));
    };
    let mut said = format!(
        "{what} since {}: {n} waiting, next try at {}",
        since.format("%FT%TZ"),
        at.format("%FT%TZ")
    );
    for a in &asks {
        for wait in a.waits.values().filter(|w| w.repeated) {
            let age = (hub.clock().now() - wait.since).num_seconds().max(0);
            said += &format!(
                "; {}#{}: {} for {age}s",
                a.task.repo, a.task.issue, wait.cause
            );
        }
        if let Some(reason) = &a.reason {
            said += &format!("; {}#{}: {reason}", a.task.repo, a.task.issue);
        }
    }
    Check::warn(list.check, said, fix)
}

#[cfg(test)]
#[tokio::test]
async fn a_malformed_list_cannot_acknowledge_a_required_retry() {
    let (bus, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    let hub = bus.connect("coordinator");
    let task = Task {
        repo: "demo".into(),
        issue: 12,
    };
    let bad = serde_json::json!({"asks":[{}]});
    let revision = hub.doc_create(LAND.doc, bad.clone()).await.unwrap();
    let due = Later::Record(Time::UNIX_EPOCH);
    assert!(set(&LAND, &hub, &task, 1, Some(due)).await.is_err());
    let kept = hub.doc_get(LAND.doc).await.unwrap().unwrap();
    assert_eq!((kept.revision, kept.value), (revision, bad));
}

#[cfg(test)]
#[tokio::test]
async fn a_silent_ask_holds_back_its_own_repository_alone() {
    let (bus, clock) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    let hub = bus.connect("coordinator");
    let retry = chrono::Duration::seconds(300);
    let at = hub.clock().now() + retry;
    // An earlier version kept one time for all. It is dropped.
    let old = serde_json::json!({"quiet_until": at, "asks": []});
    hub.doc_create(LAND.doc, old).await.unwrap();
    assert_eq!(quiet(&LAND, &hub, None).await.unwrap(), None);

    let silent = Task {
        repo: "demo".into(),
        issue: 12,
    };
    let later = Some(Later::Unanswered(at));
    set(&LAND, &hub, &silent, 1, later).await.unwrap();
    let kept = hub.doc_get(LAND.doc).await.unwrap().unwrap().value;
    assert!(kept.get("quiet_until").is_none(), "{kept}");
    for (repo, until) in [
        (Some("demo"), Some(at)),
        (Some("other"), None),
        (None, Some(at)),
    ] {
        assert_eq!(quiet(&LAND, &hub, repo).await.unwrap(), until, "{repo:?}");
    }

    // The silence of another one later leaves the time of the first as it is.
    clock.advance(retry / 2);
    let next = hub.clock().now() + retry;
    let other = Task {
        repo: "other".into(),
        issue: 14,
    };
    let later = Some(Later::Unanswered(next));
    set(&LAND, &hub, &other, 2, later).await.unwrap();
    clock.advance(retry / 2);
    for (repo, until) in [(Some("demo"), None), (Some("other"), Some(next))] {
        assert_eq!(quiet(&LAND, &hub, repo).await.unwrap(), until, "{repo:?}");
    }

    // A time that is over goes with the next change of the list.
    set(&LAND, &hub, &silent, 3, None).await.unwrap();
    let kept = hub.doc_get(LAND.doc).await.unwrap().unwrap().value;
    assert_eq!(kept["quiet"], serde_json::json!({"other": next}));
}

#[cfg(test)]
#[tokio::test]
async fn reruns_keep_the_time_that_an_earlier_version_set_for_all() {
    let (bus, clock) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    let hub = bus.connect("coordinator");
    let retry = chrono::Duration::seconds(300);
    let at = hub.clock().now() + retry;
    // It could also say that there is none.
    let none = serde_json::json!({"quiet_until": null, "asks": []});
    let first = hub.doc_create(RUN.doc, none).await.unwrap();
    assert_eq!(quiet(&RUN, &hub, None).await.unwrap(), None);
    let old = serde_json::json!({"quiet_until": at, "asks": []});
    hub.doc_update(RUN.doc, old, first).await.unwrap();
    assert_eq!(quiet(&RUN, &hub, None).await.unwrap(), Some(at));
    // Another change of the list keeps it as well.
    let task = Task {
        repo: "demo".into(),
        issue: 12,
    };
    let held = Some(Later::Held(at));
    set(&RUN, &hub, &task, 1, held).await.unwrap();
    assert_eq!(quiet(&RUN, &hub, None).await.unwrap(), Some(at));
    clock.advance(retry);
    assert_eq!(quiet(&RUN, &hub, None).await.unwrap(), None);
}

#[cfg(test)]
#[tokio::test]
async fn a_replacement_starts_its_own_wait_even_with_the_same_cause() {
    use hgl_ai_kit::Level;
    let (bus, clock) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    let hub = bus.connect("coordinator");
    let task = Task {
        repo: "demo".into(),
        issue: 12,
    };
    let retry = chrono::Duration::seconds(300);
    for list in [&LAND, &RUN] {
        for (trigger, request, expected) in [
            (1, "first", Level::Ok),
            (2, "next", Level::Ok),
            (3, "next", Level::Warn),
        ] {
            let late = Later::Waiting(hub.clock().now() + retry, request.into(), "late reply");
            set(list, &hub, &task, trigger, Some(late)).await.unwrap();
            let health = check(list, &hub).await;
            assert_eq!(health.level, expected, "{}", health.detail);
            if expected == Level::Warn {
                assert!(health.detail.contains("300s"), "{}", health.detail);
            }
            clock.advance(retry);
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn route_fault_tracks_tries_switches_to_alarm_and_clears() {
    use hgl_ai_kit::Level;
    let (bus, clock) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    let hub = bus.connect("coordinator");
    let task = Task {
        repo: "demo".into(),
        issue: 7,
    };
    let retry = chrono::Duration::seconds(300);
    let first_since = hub.clock().now();

    // Another retry list with an earlier due time must not mask a route fault.
    set(
        &LAND,
        &hub,
        &task,
        1,
        Some(Later::Record(
            hub.clock().now() + chrono::Duration::seconds(60),
        )),
    )
    .await
    .unwrap();

    for (try_num, expect_alarm) in [(1, false), (2, false), (3, true)] {
        let due = hub.clock().now() + retry;
        assert!(
            fault(&hub, &task, try_num, due, "land reply id mismatch", 3)
                .await
                .unwrap()
        );
        let lists = RetryLists::read(&hub).await.unwrap();
        let entry = lists.for_task(&task, hub.clock().now()).unwrap();
        assert_eq!(entry.kind, RetryKind::Bind);
        assert!(entry.fault);
        assert!(!entry.unread);
        assert_eq!(entry.alarm, expect_alarm, "try {try_num}");
        assert_eq!(entry.since, first_since);
        assert_eq!(entry.at, due);
        assert_eq!(entry.reason.as_deref(), Some("land reply id mismatch"));
        assert_eq!(listed(&BIND, &hub, &task).await.unwrap(), Some(true));
        let health = check(&BIND, &hub).await;
        assert_eq!(health.level, Level::Warn);
        assert!(
            health.detail.contains("a route failed"),
            "{}",
            health.detail
        );
        assert!(
            health.detail.contains("demo#7: land reply id mismatch"),
            "{}",
            health.detail
        );
        clock.advance(retry);
    }

    assert!(clear_fault(&hub, &task).await.unwrap());
    assert!(!clear_fault(&hub, &task).await.unwrap());
    assert_eq!(listed(&BIND, &hub, &task).await.unwrap(), None);
    assert_eq!(check(&BIND, &hub).await.level, Level::Ok);
}
