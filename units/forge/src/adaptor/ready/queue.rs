//! The kit has one consumer cursor. Hand off transient failures to a
//! durable FIFO for the assigned task before releasing that cursor.
//! The single kit producer appends immutable slots. A task's single
//! worker advances its cursor after publication, refusal or a kit skip.
use super::{
    Assignment, Attempt, Handled, Hub, Ingress, Message, Result, Work, apply, checked, digest,
    lookup, refuse, resume_unskip, retry,
};
use crate::adaptor::read::{backoff, transient_lookup};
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
        return apply(ingress, hub, row, &work, Attempt::Unskip).await;
    }
    let Some((row, work)) = checked(ingress, msg)? else {
        return Ok(());
    };
    let mut cursor = Cursor::load(hub, row).await?;
    let mut pending = cursor.front(hub).await?;
    if pending.is_none() {
        match apply(ingress, hub, row, &work, Attempt::Delivery).await {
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
// override receipt and the transition from aside to termed. A retry and
// a skip compete for the same stuck revision.
async fn run_front(ingress: &Ingress, row: &Assignment, work: &Work) -> Result<Front> {
    let hub = ingress.hub.as_ref();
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
    let mut held = json!({
        "place": place,
        "message": original["message"],
        "consumer": hub.identity(),
        "hold": "trying",
        "why": "retrying deferred Ready"
    });
    let taken = match hub.doc_get(&key).await.map_err(|_| retry())? {
        None => None,
        Some(doc) => {
            if doc.value["place"] != held["place"] || doc.value["consumer"] != hub.identity() {
                return Err(retry());
            }
            match doc.value["hold"].as_str() {
                Some("termed") => return Ok(Front::Settled),
                Some("aside") => return Err(retry()),
                // A past marker can also be from a kit retry of the
                // original handoff. Replaying uses the original Ready ID.
                Some("trying" | "stuck" | "past") => Some(
                    hub.doc_update(&key, held.clone(), doc.revision)
                        .await
                        .map_err(|_| retry())?,
                ),
                _ => return Err(retry()),
            }
        }
    };
    let outcome = apply(ingress, hub, row, work, Attempt::Delivery).await;
    if let Err(Handled::Stuck(why)) = outcome {
        held["hold"] = json!("stuck");
        held["why"] = json!(why);
        match taken {
            Some(r) => hub.doc_update(&key, held, r).await,
            None => hub.doc_create(&key, held).await,
        }
        .map_err(|_| retry())?;
        // A skip releases the next item without waiting for retry time.
        let mut watch = hub.doc_watch(&key).await.map_err(|_| retry())?;
        let termed = async {
            while let Some(Ok(doc)) = watch.next().await {
                if doc.value["hold"] == "termed" {
                    return Ok(Front::Settled);
                }
            }
            Err(retry())
        };
        return tokio::select! {
            done = termed => done,
            () = backoff(hub) => Ok(Front::Retry),
        };
    }
    if let Err(Handled::Refused(reason)) = outcome {
        tracing::warn!(repo=%row.repo,issue=row.issue,%reason,"deferred Ready refused");
    }
    if let Some(r) = taken {
        held["hold"] = json!("past");
        hub.doc_update(&key, held, r).await.map_err(|_| retry())?;
    }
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

async fn drain_one(ingress: &Ingress, row: &Assignment) -> Result<bool> {
    let hub = ingress.hub.as_ref();
    let cursor = Cursor::load(hub, row).await?;
    let Some(work) = cursor.front(hub).await? else {
        return Ok(false);
    };
    if let Front::Settled = run_front(ingress, row, &work).await? {
        cursor.advance(hub).await?;
    }
    Ok(true)
}

pub(in crate::adaptor) fn workers(ingress: &Arc<Ingress>) -> JoinSet<()> {
    let mut set = JoinSet::new();
    for row in ingress.ready.iter().cloned() {
        let ingress = ingress.clone();
        set.spawn(async move {
            loop {
                match drain_one(&ingress, &row).await {
                    Ok(true) => continue,
                    Ok(false) => row.wake.notified().await,
                    Err(_) => backoff(ingress.hub.as_ref()).await,
                }
            }
        });
    }
    set
}
