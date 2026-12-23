//! A row parked for the task timeline has no event of its own to retry it.
//! The waits document lists each such task with the place its timeline
//! must be folded through. The watcher only publishes one wake decision
//! per bound once state has folded that far. The coordinator consumes it
//! in EVT order with every other event and routes the task again.
use crate::{Task, timeline};
use anyhow::Result;
use futures::{StreamExt, stream::SelectAll};
use hgl_ai_kit::{About, Draft, Hub, HubError};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{collections::BTreeMap, sync::Arc};

pub(crate) const WAITS: &str = "doc.coordinator.waits";
pub(crate) const RULE: &str = "timeline-caught-up";

#[derive(Default, Serialize, Deserialize)]
struct Waits {
    waits: Vec<Wait>,
}

#[derive(Serialize, Deserialize)]
struct Wait {
    #[serde(flatten)]
    task: Task,
    through: u64,
}

fn list(value: serde_json::Value) -> Result<BTreeMap<Task, u64>> {
    let waits: Waits = serde_json::from_value(value)?;
    Ok(waits
        .waits
        .into_iter()
        .map(|w| (w.task, w.through))
        .collect())
}

/// Record, move or clear the bound a task waits for.
pub(crate) async fn set(hub: &dyn Hub, task: &Task, through: Option<u64>) -> Result<()> {
    loop {
        let doc = hub.doc_get(WAITS).await?;
        let mut waits = match &doc {
            Some(d) => list(d.value.clone())?,
            None => BTreeMap::new(),
        };
        let before = waits.get(task).copied();
        if before == through {
            return Ok(());
        }
        match through {
            Some(at) => waits.insert(task.clone(), at),
            None => waits.remove(task),
        };
        let waits = Waits {
            waits: waits
                .into_iter()
                .map(|(task, through)| Wait { task, through })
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

pub(crate) fn id(task: &Task, through: u64) -> String {
    format!("wake-{through}-{}", crate::review::scope(task))
}

async fn publish(hub: &dyn Hub, task: &Task, through: u64) -> Result<()> {
    let reason = format!("task timeline folded through {through}");
    once(hub, task, id(task, through), through, RULE, "again", reason).await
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

/// Report that the bridge refused a worker for the room that an event made.
pub(crate) async fn unassigned(hub: &dyn Hub, task: &Task, at: u64, why: &str) -> Result<()> {
    let id = format!("unassigned-{at}-{}", crate::review::scope(task));
    let reason = format!("bind refused: {why}");
    once(hub, task, id, at, "queue-assign", "park", reason).await
}

/// Report that an operator's repeat of a review request did not go out.
pub(crate) async fn unasked(hub: &dyn Hub, task: &Task, at: u64, why: &str) -> Result<()> {
    let id = format!("unasked-{at}-{}", crate::review::scope(task));
    let reason = format!("the reviewer is not asked again: {why}");
    once(hub, task, id, at, "override", "park", reason).await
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

/// Publish a wake for each listed task whose timeline has caught up.
pub async fn wakes(hub: &dyn Hub) -> Result<()> {
    let Some(doc) = hub.doc_get(WAITS).await? else {
        return Ok(());
    };
    for (task, through) in list(doc.value)? {
        if timeline::folded(hub, &task)
            .await?
            .is_some_and(|f| f >= through)
        {
            publish(hub, &task, through).await?;
        }
    }
    Ok(())
}

/// Wake each parked row, and each land ask and operator's step that is due
/// again.
pub async fn watch(hub: Arc<dyn Hub>) -> Result<()> {
    tokio::select! {
        ended = timelines(hub.clone()) => ended,
        ended = crate::again::watch(&crate::again::LAND, hub.clone()) => ended,
        ended = crate::again::watch(&crate::again::STEP, hub) => ended,
    }
}

/// Follow the waits document and each listed task's timeline. A watch
/// opened while its document is first written can start after that write,
/// so each opened watch is reconciled with a read of the current value. A
/// restart resumes from the persisted list.
async fn timelines(hub: Arc<dyn Hub>) -> Result<()> {
    let mut waits_doc = hub.doc_watch(WAITS).await?;
    let mut waits = BTreeMap::new();
    let mut timelines = SelectAll::new();
    let mut current = hub.doc_get(WAITS).await?;
    loop {
        if let Some(doc) = current.take() {
            waits = if doc.is_deleted() {
                BTreeMap::new()
            } else {
                list(doc.value)?
            };
            timelines = SelectAll::new();
            for (task, through) in &waits {
                let docs = hub.doc_watch(&timeline::key(task)).await?;
                let owned: Task = task.clone();
                timelines.push(docs.map(move |d| (owned.clone(), d)).boxed());
                if timeline::folded(hub.as_ref(), task)
                    .await?
                    .is_some_and(|f| f >= *through)
                {
                    publish(hub.as_ref(), task, *through).await?;
                }
            }
        }
        tokio::select! {
            doc = waits_doc.next() => {
                let Some(doc) = doc else { return Ok(()) };
                current = Some(doc?);
            }
            Some((task, doc)) = timelines.next(), if !timelines.is_empty() => {
                let doc = doc?;
                if let Some(through) = waits.get(&task)
                    && timeline::folded_in(&doc.value).is_some_and(|f| f >= *through)
                {
                    publish(hub.as_ref(), &task, *through).await?;
                }
            }
        }
    }
}
