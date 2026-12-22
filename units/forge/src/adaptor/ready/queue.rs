//! The kit has one consumer cursor. Hand off transient failures to a
//! durable FIFO for the assigned task before releasing that cursor.
//! The single kit producer appends immutable slots. A task's single
//! worker advances its cursor after publication, refusal or a kit skip.
use super::{
    Assignment, Attempt, Handled, Hub, Ingress, Message, Result, Work, apply, checked, digest,
    lookup, refuse, resume_unskip, retry,
};
use crate::adaptor::read::{backoff, pause, transient_lookup};
use futures::StreamExt;
use hgl_ai_kit::{Aside, Check, Revision};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::task::JoinSet;

struct Cursor {
    key: String,
    revision: Option<Revision>,
    next: u64,
}

impl Cursor {
    async fn load(hub: &dyn Hub, row: &Assignment) -> Result<Self> {
        let key = format!("doc.forge.retry.{}", digest(&(&row.repo, row.issue)));
        let saved = hub.doc_get(&key).await.map_err(|_| retry())?;
        let (revision, next) = match saved {
            Some(doc) => (Some(doc.revision), doc.value.as_u64().ok_or_else(retry)?),
            None => (None, 0),
        };
        Ok(Self {
            key,
            revision,
            next,
        })
    }

    async fn front(&self, hub: &dyn Hub) -> Result<Option<Work>> {
        let slot = format!("{}.{}", self.key, self.next);
        hub.doc_get(&slot)
            .await
            .map_err(|_| retry())?
            .map(|doc| serde_json::from_value(doc.value).map_err(|_| retry()))
            .transpose()
    }

    async fn advance(self, hub: &dyn Hub) -> Result<()> {
        let next = json!(self.next + 1);
        match self.revision {
            Some(r) => hub.doc_update(&self.key, next, r).await,
            None => hub.doc_create(&self.key, next).await,
        }
        .map_err(|_| retry())?;
        Ok(())
    }
}

pub(in crate::adaptor) async fn handle(ingress: &Ingress, hub: &dyn Hub, msg: &Message) -> Handled {
    receive(ingress, hub, msg)
        .await
        .err()
        .unwrap_or(Handled::Done)
}

async fn leased(hub: &dyn Hub, msg: &Message) -> Result<bool> {
    let name = format!("doc.forge.aside.{}", msg.env.id);
    let aside = match hub.doc_get(&name).await {
        Ok(doc) => doc,
        Err(e) if transient_lookup(&e) => {
            // A kit skip must have set the delivery aside before unskip.
            // Return ordinary delivery failures to the kit for retry.
            let held = format!("doc.forge.stuck.{}", msg.env.id);
            if !lookup(hub, &held).await?.is_some_and(|doc| {
                matches!(doc.value["hold"].as_str(), Some("aside" | "termed"))
                    && doc.value["place"] == json!(msg.place)
            }) {
                return Err(retry());
            }
            backoff(hub).await;
            lookup(hub, &name).await?
        }
        Err(_) => return Err(retry()),
    };
    let Some(doc) = aside else {
        return Ok(false);
    };
    let aside: Aside = serde_json::from_value(doc.value).map_err(|_| refuse())?;
    if aside.place != msg.place || aside.unskip.is_none() {
        return Err(refuse());
    }
    Ok(true)
}

async fn receive(ingress: &Ingress, hub: &dyn Hub, msg: &Message) -> Result<()> {
    // A kit unskip must finish inline under its fenced hub. Reconcile
    // a prior commit before asking whether new work is still authorized.
    if leased(hub, msg).await? {
        if resume_unskip(ingress, hub, msg).await? {
            return Ok(());
        }
        let (row, work) = checked(ingress, msg)?.ok_or_else(refuse)?;
        // The kit can skip before deferral. Its aside alone cannot
        // prove which assignment applied to the original delivery.
        let saved = lookup(hub, &source(&work.id)).await?.ok_or_else(refuse)?;
        if saved.value != original(&work, msg) {
            return Err(refuse());
        }
        return apply(ingress, hub, row, &work, Attempt::Unskip, None).await;
    }
    let Some((row, work)) = checked(ingress, msg)? else {
        return Ok(());
    };
    let mut cursor = Cursor::load(hub, row).await?;
    let mut pending = cursor.front(hub).await?;
    if pending.is_none() {
        match apply(ingress, hub, row, &work, Attempt::Delivery, None).await {
            Err(Handled::Stuck(_)) => (),
            outcome => return outcome,
        }
    }
    // Resolve a lost append reply without duplicating a queued Ready.
    while let Some(older) = pending {
        if older.id == work.id {
            row.wake.notify_one();
            return Ok(());
        }
        cursor.next += 1;
        pending = cursor.front(hub).await?;
    }
    // Keep the whole original at its place for skip, independently of
    // the event retention window. A lost write reply is safe to replay.
    let name = source(&work.id);
    let original = original(&work, msg);
    match hub.doc_get(&name).await.map_err(|_| retry())? {
        Some(saved) if saved.value != original => return Err(refuse()),
        Some(_) => (),
        None => {
            hub.doc_create(&name, original).await.map_err(|_| retry())?;
        }
    }
    let slot = format!("{}.{}", cursor.key, cursor.next);
    // A lost reply can hide a committed slot. Even if the kit skips the
    // original delivery before retry, the worker must observe settlement.
    let appended = hub.doc_create(&slot, json!(work)).await;
    row.wake.notify_one();
    appended.map(|_| ()).map_err(|_| retry())
}

fn source(id: &str) -> String {
    format!("doc.forge.deferred.{id}")
}

fn original(work: &Work, msg: &Message) -> Value {
    json!({"assignment":work.assignment,"message":msg.to_json(),"place":msg.place})
}

enum Front {
    Settled,
    Retry,
}

// Cooperate with the kit's documented doc.<unit>.stuck protocol
// (kit/README.md). Only after settlement of the original delivery does
// this FIFO become the consumer. The kit alone owns the aside, the
// override receipt and the transition from aside to termed.
//
// A skip takes only a `stuck` record. Provider reads can wait on the forge
// for a long time, so the record stays `stuck` through them, and a skip
// stops the retry there as a restart would. The retry takes the record as
// `trying` for the writes alone. Both go by the same revision, so a Ready
// that was skipped never starts a write.
pub(super) struct Held<'a> {
    hub: &'a dyn Hub,
    key: String,
    record: Value,
    revision: Revision,
}

impl<'a> Held<'a> {
    // `None`: the kit has terminated it.
    async fn take(hub: &'a dyn Hub, work: &Work) -> Result<Option<Self>> {
        let original = hub
            .doc_get(&source(&work.id))
            .await
            .map_err(|_| retry())?
            .ok_or_else(retry)?
            .value;
        let place = serde_json::from_value(original["place"].clone()).map_err(|_| retry())?;
        if !hub
            .settled(hub.identity(), crate::adaptor::ROLE, &place)
            .await
            .map_err(|_| retry())?
        {
            return Err(retry());
        }
        let key = format!("doc.forge.stuck.{}", work.id);
        let mut record = json!({
            "place": place,
            "message": original["message"],
            "consumer": hub.identity(),
            "hold": "stuck",
            "why": "retrying deferred Ready"
        });
        let revision = match hub.doc_get(&key).await.map_err(|_| retry())? {
            None => hub.doc_create(&key, record.clone()).await,
            Some(doc) => {
                if doc.value["place"] != record["place"] || doc.value["consumer"] != hub.identity()
                {
                    return Err(retry());
                }
                match doc.value["hold"].as_str() {
                    Some("termed") => return Ok(None),
                    Some("aside") => return Err(retry()),
                    Some("stuck") => record["why"] = doc.value["why"].clone(),
                    // A past marker can also be from a kit retry of the
                    // original handoff. Replaying uses the original Ready ID.
                    Some("trying" | "past") => (),
                    _ => return Err(retry()),
                }
                if doc.value == record {
                    Ok(doc.revision)
                } else {
                    hub.doc_update(&key, record.clone(), doc.revision).await
                }
            }
        }
        .map_err(|_| retry())?;
        Ok(Some(Self {
            hub,
            key,
            record,
            revision,
        }))
    }

    async fn set(&mut self, hold: &str) -> Result<()> {
        self.record["hold"] = json!(hold);
        self.revision = self
            .hub
            .doc_update(&self.key, self.record.clone(), self.revision)
            .await
            .map_err(|_| retry())?;
        Ok(())
    }

    /// From here a skip waits. An error means that a skip came first.
    pub(super) async fn writing(&mut self) -> Result<()> {
        self.set("trying").await
    }

    /// The writes are over, and slow reads follow.
    pub(super) async fn written(&mut self) -> Result<()> {
        self.set("stuck").await
    }
}

// The forge can stay down for hours. Each retry repeats all its reads.
fn delay(failures: u32) -> i64 {
    1 << failures.min(5)
}

async fn run_front(
    ingress: &Ingress,
    row: &Assignment,
    work: &Work,
    failures: u32,
) -> Result<Front> {
    let hub = ingress.hub.as_ref();
    let Some(mut held) = Held::take(hub, work).await? else {
        return Ok(Front::Settled);
    };
    let mut watch = hub.doc_watch(&held.key).await.map_err(|_| retry())?;
    let termed = async {
        while let Some(Ok(doc)) = watch.next().await {
            if doc.value["hold"] == "termed" {
                return Ok(Front::Settled);
            }
        }
        Err(retry())
    };
    tokio::pin!(termed);
    let outcome = tokio::select! {
        // A skip releases the next item without waiting for the forge.
        done = &mut termed => return done,
        outcome = apply(ingress, hub, row, work, Attempt::Delivery, Some(&mut held)) => outcome,
    };
    if let Err(Handled::Stuck(why)) = outcome {
        if held.record["hold"] != "stuck" || held.record["why"] != json!(why) {
            held.record["why"] = json!(why);
            // On a conflict a skip has it. Its next step is `termed`.
            let _ = held.set("stuck").await;
        }
        return tokio::select! {
            done = termed => done,
            () = pause(hub, delay(failures)) => Ok(Front::Retry),
        };
    }
    if let Err(Handled::Refused(reason)) = outcome {
        tracing::warn!(repo=%row.repo,issue=row.issue,%reason,"deferred Ready refused");
    }
    held.set("past").await?;
    Ok(Front::Settled)
}

pub(in crate::adaptor) async fn checks(ingress: &Ingress, hub: &dyn Hub) -> Vec<Check> {
    let mut checks = Vec::new();
    for row in &ingress.ready {
        let name = format!("ready-{}-{}", row.repo, row.issue);
        let front = async { Cursor::load(hub, row).await?.front(hub).await }.await;
        match front {
            Ok(None) => (),
            Ok(Some(work)) => checks.push(Check::fail(
                name,
                format!("Ready {} is pending", work.id),
                format!(
                    "repair the forge or use override forge skip for {}",
                    work.id
                ),
            )),
            Err(_) => checks.push(Check::fail(
                name,
                "cannot read pending Ready",
                "check hub access",
            )),
        }
    }
    checks
}

async fn drain_one(ingress: &Ingress, row: &Assignment, failures: &mut u32) -> Result<bool> {
    let hub = ingress.hub.as_ref();
    let cursor = Cursor::load(hub, row).await?;
    let Some(work) = cursor.front(hub).await? else {
        return Ok(false);
    };
    match run_front(ingress, row, &work, *failures).await? {
        Front::Settled => {
            *failures = 0;
            cursor.advance(hub).await?;
        }
        Front::Retry => *failures = failures.saturating_add(1),
    }
    Ok(true)
}

pub(in crate::adaptor) fn workers(ingress: &Arc<Ingress>) -> JoinSet<()> {
    let mut set = JoinSet::new();
    for row in ingress.ready.iter().cloned() {
        let ingress = ingress.clone();
        set.spawn(async move {
            let mut failures = 0;
            loop {
                match drain_one(&ingress, &row, &mut failures).await {
                    Ok(true) => continue,
                    Ok(false) => row.wake.notified().await,
                    Err(_) => backoff(ingress.hub.as_ref()).await,
                }
            }
        });
    }
    set
}

#[cfg(test)]
mod tests {
    #[test]
    fn retries_back_off_to_a_bound() {
        let delays = [0, 1, 2, 3, 4, 5, 6, u32::MAX].map(super::delay);
        assert_eq!(delays, [1, 2, 4, 8, 16, 32, 32, 32]);
    }
}
