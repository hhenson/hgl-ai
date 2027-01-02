//! A row parked for the task timeline has no event of its own to retry it.
//! The waits document lists each such task with the place its timeline
//! must be folded through. The watcher only publishes one wake decision
//! per bound once state has folded that far. The coordinator consumes it
//! in EVT order with every other event and routes the task again.
//! A task that is due a worker before state has its document waits in the
//! same list, for the document's own fold (#3559). State writes a timeline
//! before the task's document, so neither stands for the other.
use crate::{Kept, Live, Task, evt::Origin, timeline};
use anyhow::Result;
use futures::{
    StreamExt,
    future::{AbortHandle, Abortable},
    stream::{self, SelectAll},
};
use hgl_ai_kit::{About, Check, Doc, Draft, Hub, HubError};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{collections::BTreeMap, convert::Infallible, sync::Arc};

pub(crate) const WAITS: &str = "doc.coordinator.waits";
const TIMELINE_RULE: &str = "timeline-caught-up";
const TASK_RULE: &str = "task-caught-up";

/// The document of state that a wait is for.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum On {
    #[default]
    Timeline,
    Task,
}

impl On {
    fn is_timeline(&self) -> bool {
        *self == On::Timeline
    }

    fn key(self, task: &Task) -> String {
        match self {
            On::Timeline => timeline::key(task),
            On::Task => format!("doc.state.task.{}", task.key()),
        }
    }

    async fn folded(self, hub: &dyn Hub, task: &Task) -> Result<Option<u64>> {
        match hub.doc_get(&self.key(task)).await? {
            Some(doc) => self.folded_in(hub, &doc).await,
            None => Ok(None),
        }
    }

    /// The place that this document is folded through. State names no EVT with
    /// it. A task's document from before today's was made says nothing of a
    /// place there.
    async fn folded_in(self, hub: &dyn Hub, doc: &Doc) -> Result<Option<u64>> {
        if self == On::Task && Origin::today(hub).await?.after(doc.created) {
            return Ok(None);
        }
        Ok(timeline::folded_in(&doc.value))
    }
}

/// Whether a decision of this rule wakes its task.
pub(crate) fn wakes_by(rule: &serde_json::Value) -> bool {
    rule == TIMELINE_RULE || rule == TASK_RULE
}

type Listed = BTreeMap<(Task, On), u64>;

#[derive(Default, Serialize, Deserialize)]
struct Waits {
    waits: Vec<Wait>,
}

#[derive(Serialize, Deserialize)]
struct Wait {
    #[serde(flatten)]
    task: Task,
    through: u64,
    #[serde(default, skip_serializing_if = "On::is_timeline")]
    on: On,
}

fn list(value: serde_json::Value) -> Result<Listed> {
    let waits: Waits = serde_json::from_value(value)?;
    Ok(waits
        .waits
        .into_iter()
        .map(|w| ((w.task, w.on), w.through))
        .collect())
}

/// Record, move or clear the bound a task waits for.
pub(crate) async fn set(hub: &dyn Hub, task: &Task, on: On, through: Option<u64>) -> Result<()> {
    let key = (task.clone(), on);
    loop {
        let doc = hub.doc_get(WAITS).await?;
        let mut waits = match &doc {
            Some(d) => list(d.value.clone())?,
            None => BTreeMap::new(),
        };
        let before = waits.get(&key).copied();
        if before == through {
            return Ok(());
        }
        match through {
            Some(at) => waits.insert(key.clone(), at),
            None => waits.remove(&key),
        };
        let waits = Waits {
            waits: waits
                .into_iter()
                .map(|((task, on), through)| Wait { task, through, on })
                .collect(),
        };
        let value = serde_json::to_value(&waits)?;
        let written = match &doc {
            Some(d) => hub.doc_update(WAITS, value, d.revision).await,
            None => hub.doc_create(WAITS, value).await,
        };
        match written {
            Ok(_) => return Ok(()),
            // Another writer moved the list: read it again.
            Err(HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

async fn publish(hub: &dyn Hub, task: &Task, on: On, through: u64) -> Result<()> {
    let scope = crate::review::scope(task);
    let (id, rule, what) = match on {
        On::Timeline => (format!("wake-{through}-{scope}"), TIMELINE_RULE, "timeline"),
        On::Task => (
            format!("wake-task-{through}-{scope}"),
            TASK_RULE,
            "document",
        ),
    };
    let reason = format!("task {what} folded through {through}");
    once(hub, task, id, through, rule, "again", reason).await
}

/// Wake a task again that waits for its document, after an operator's step
/// that stood in the way was refused. Where state is still behind, the task
/// waits on, and the wake of its wait is still to come.
pub(crate) async fn renew(hub: &dyn Hub, task: &Task, through: u64, step: &str) -> Result<()> {
    let id = format!("wake-task-{through}-{}-{step}", crate::review::scope(task));
    let reason = "an operator's step was refused while the task waited for its document".into();
    once(hub, task, id, through, TASK_RULE, "again", reason).await
}

/// Tell the author of a Ready at a head that was sent back what it waits for.
pub(crate) async fn sent_back(hub: &dyn Hub, task: &Task, ready: u64, order: &str) -> Result<()> {
    let id = format!("sent-back-{ready}-{}", crate::review::scope(task));
    let reason = format!("this head was sent back by {order}: waiting for a new head");
    once(hub, task, id, ready, "ready-review", "park", reason).await
}

/// Report a landing that the forge's own account of the PR contradicts.
pub(crate) async fn unlanded(hub: &dyn Hub, task: &Task, place: u64, why: &str) -> Result<()> {
    let id = format!("unlanded-{place}-{}", crate::review::scope(task));
    let reason = format!("landing at EVT {place} does not end the task: {why}");
    once(hub, task, id, place, "task-end", "park", reason).await
}

/// Say that nothing runs for a task until work that was not run is asked for
/// again. `place` is that of the event which said so.
pub(crate) async fn not_run(hub: &dyn Hub, task: &Task, place: u64, why: String) -> Result<()> {
    let id = format!("not-run-{place}-{}", crate::review::scope(task));
    once(hub, task, id, place, "not-run", "park", why).await
}

/// A definite refusal ends the automatic offer instead of its route decision.
pub(crate) fn refused_offer(task: &Task, trigger: u64) -> (String, &'static str) {
    let scope = crate::review::scope(task);
    (
        format!("queue-refused-{trigger}-{scope}"),
        "queue-bind-refused",
    )
}

/// Report that the bridge refused a worker for the room that an event made.
pub(crate) async fn unassigned(
    hub: &dyn Hub,
    task: &Task,
    at: u64,
    admission: Option<u64>,
    why: &str,
) -> Result<()> {
    let reason = format!("bind refused: {why}");
    let (id, rule) = match admission {
        Some(trigger) => refused_offer(task, trigger),
        None => (
            format!("unassigned-{at}-{}", crate::review::scope(task)),
            "queue-assign",
        ),
    };
    once(hub, task, id, admission.unwrap_or(at), rule, "park", reason).await
}

/// Report that an operator's repeat of a review request did not go out.
pub(crate) async fn unasked(hub: &dyn Hub, task: &Task, at: u64, why: &str) -> Result<()> {
    let id = format!("unasked-{at}-{}", crate::review::scope(task));
    let reason = format!("the reviewer is not asked again: {why}");
    once(hub, task, id, at, "override", "park", reason).await
}

/// Report that the controller's one more turn did not go out.
pub(crate) async fn not_given(hub: &dyn Hub, task: &Task, at: u64, why: &str) -> Result<()> {
    let id = format!("not-given-{at}-{}", crate::review::scope(task));
    let reason = format!("the worker gets no more turn: {why}");
    once(hub, task, id, at, "asked", "park", reason).await
}

/// Report a proof that earns no credit because its history is incomplete.
pub(crate) async fn unproved(
    hub: &dyn Hub,
    task: &Task,
    place: u64,
    cutoff: u64,
    gap: u64,
) -> Result<()> {
    let id = format!("unproved-{place}-{}", crate::review::scope(task));
    let reason = format!(
        "proof at EVT {place} earns no credit: EVT place {gap} is unavailable, so an \
         earlier copy at or below revocation cutoff {cutoff} cannot be ruled out"
    );
    once(hub, task, id, place, "proof-history", "park", reason).await
}

pub(crate) async fn once(
    hub: &dyn Hub,
    task: &Task,
    id: String,
    trigger: u64,
    rule: &str,
    action: &str,
    reason: String,
) -> Result<()> {
    if hub.fetch(&id).await?.is_some() {
        return Ok(());
    }
    let body = json!({"trigger":trigger,"rule":rule,"action":action,"state":"not-acted",
        "to":null,"candidates":[],"reason":reason});
    let event = Draft::new("evt.coordinator.decision", body)
        .v(2)
        .id(id)
        .about(About {
            repo: Some(task.repo.clone()),
            issue: Some(task.issue),
            ..Default::default()
        });
    hub.publish(event).await?;
    Ok(())
}

/// Publish a wake for each wait whose document has caught up, for an allowance
/// that is back and for a question to the owner that is over.
pub async fn wakes(hub: &dyn Hub) -> Result<()> {
    crate::allowance::wakes(hub).await?;
    crate::question::wakes(hub).await?;
    crate::waits_for::wakes(hub).await?;
    let Some(doc) = hub.doc_get(WAITS).await? else {
        return Ok(());
    };
    for ((task, on), through) in list(doc.value)? {
        if on.folded(hub, &task).await?.is_some_and(|f| f >= through) {
            publish(hub, &task, on, through).await?;
        }
    }
    Ok(())
}

/// The tasks that state has yet to catch up with, for the health check.
pub(crate) async fn check(hub: &dyn Hub) -> Check {
    const NAME: &str = "task-documents";
    match behind(hub).await {
        Ok(tasks) if tasks.is_empty() => Check::ok(NAME, "no task waits for state"),
        Ok(tasks) => Check::warn(
            NAME,
            format!("waiting for state: {}", tasks.join(", ")),
            "check that state runs and folds events",
        ),
        Err(_) => Check::warn(
            NAME,
            format!("{WAITS} cannot be read"),
            "check the hub and the coordinator's documents",
        ),
    }
}

async fn behind(hub: &dyn Hub) -> Result<Vec<String>> {
    let mut found = Vec::new();
    let Some(doc) = hub.doc_get(WAITS).await? else {
        return Ok(found);
    };
    let now = hub.clock().now();
    for ((task, on), through) in list(doc.value)? {
        if on == On::Task && on.folded(hub, &task).await?.is_none_or(|f| f < through) {
            let since = wait_since(hub, &task).await.unwrap_or(doc.created);
            let age = (now - since).num_seconds().max(0);
            found.push(format!(
                "{}#{} to EVT {through} for {age}s",
                task.repo, task.issue
            ));
        }
    }
    Ok(found)
}

async fn wait_since(hub: &dyn Hub, task: &Task) -> Option<hgl_ai_kit::Time> {
    let key = format!("doc.coordinator.wait.task.{}", task.key());
    let doc = hub.doc_get(&key).await.ok()??;
    let wait: hgl_ai_kit::wait::Wait = hgl_ai_kit::contract::read(&doc.value).ok()?;
    Some(wait.since)
}

/// Wake each parked row, each ask, bind and operator's step that is due again,
/// and the tasks that wait for an allowance or for the owner.
pub async fn watch(hub: Arc<dyn Hub>, tuning: Live, kept: Kept) -> Infallible {
    use crate::{again, allowance, question, waits_for, watcher::supervise};
    let shared = hub.as_ref();
    let retry = |list: &'static again::List| {
        supervise(shared, &tuning, list.doc, move || {
            again::watch(list, shared)
        })
    };
    tokio::select! {
        never = supervise(shared, &tuning, WAITS, || folds(hub.clone())) => match never {},
        never = retry(&again::LAND) => match never {},
        never = retry(&again::STEP) => match never {},
        never = retry(&again::BIND) => match never {},
        never = retry(&again::RUN) => match never {},
        never = supervise(shared, &tuning, question::HELD, || question::watch(hub.clone(), &tuning, kept.clone())) => match never {},
        never = supervise(shared, &tuning, allowance::WAITS, || allowance::watch(hub.clone(), kept.clone())) => match never {},
        never = supervise(shared, &tuning, waits_for::PREFIX, || waits_for::watch(hub.clone())) => match never {},
    }
}

/// Follow the waits document and the document of each wait. A watch
/// opened while its document is first written can start after that write,
/// so each opened watch is reconciled with a read of the current value. A
/// restart resumes from the persisted list.
async fn folds(hub: Arc<dyn Hub>) -> Result<()> {
    let mut waits_doc = hub.doc_watch(WAITS).await?;
    let mut waits = Listed::new();
    let mut readers = BTreeMap::<_, AbortHandle>::new();
    let mut docs = SelectAll::new();
    let mut current = hub.doc_get(WAITS).await?;
    loop {
        if let Some(doc) = current.take() {
            let next = if doc.is_deleted() {
                BTreeMap::new()
            } else {
                list(doc.value)?
            };
            readers.retain(|wait, handle| {
                let keep = next.contains_key(wait);
                if !keep {
                    handle.abort();
                }
                keep
            });
            for (wait, through) in &next {
                if waits.get(wait) == Some(through) {
                    continue;
                }
                let (task, on) = wait;
                if let std::collections::btree_map::Entry::Vacant(entry) =
                    readers.entry(wait.clone())
                {
                    let key = on.key(task);
                    let watched = hub.doc_watch(&key).await?;
                    let owned = wait.clone();
                    let end = stream::once(async move {
                        Err(HubError::Invalid(format!("watch ended for {key}")))
                    });
                    let changes = watched.chain(end).map(move |d| (owned.clone(), d));
                    let (handle, registration) = AbortHandle::new_pair();
                    entry.insert(handle);
                    docs.push(Abortable::new(changes, registration).boxed());
                }
                let folded = on.folded(hub.as_ref(), task).await?;
                if folded.is_some_and(|f| f >= *through) {
                    publish(hub.as_ref(), task, *on, *through).await?;
                }
            }
            waits = next;
        }
        tokio::select! {
            doc = waits_doc.next() => {
                let Some(doc) = doc else { return Ok(()) };
                current = Some(doc?);
            }
            Some((wait, doc)) = docs.next(), if !docs.is_empty() => {
                let doc = doc?;
                let folded = wait.1.folded_in(hub.as_ref(), &doc).await?;
                if let Some(through) = waits.get(&wait)
                    && folded.is_some_and(|f| f >= *through)
                {
                    publish(hub.as_ref(), &wait.0, wait.1, *through).await?;
                }
            }
        }
    }
}
