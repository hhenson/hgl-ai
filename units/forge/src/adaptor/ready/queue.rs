//! The kit has one consumer cursor. Hand off transient failures to a
//! durable FIFO for the assigned task before releasing that cursor.
//! The single kit producer appends immutable slots. A task's single
//! worker advances its cursor only after the result is durable or refused.
use super::{
    Assignment, Handled, Hub, Ingress, Message, Result, Work, apply, checked, digest, retry,
};
use crate::adaptor::read::backoff;
use hgl_ai_kit::Revision;
use serde_json::json;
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

async fn receive(ingress: &Ingress, hub: &dyn Hub, msg: &Message) -> Result<()> {
    let Some((row, work)) = checked(ingress, msg)? else {
        return Ok(());
    };
    let mut cursor = Cursor::load(hub, row).await?;
    let mut pending = cursor.front(hub).await?;
    if pending.is_none() {
        match apply(ingress, hub, row, &work).await {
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
    let slot = format!("{}.{}", cursor.key, cursor.next);
    hub.doc_create(&slot, json!(work))
        .await
        .map_err(|_| retry())?;
    row.wake.notify_one();
    Ok(())
}

async fn drain_one(ingress: &Ingress, row: &Assignment) -> Result<bool> {
    let hub = ingress.hub.as_ref();
    let cursor = Cursor::load(hub, row).await?;
    let Some(work) = cursor.front(hub).await? else {
        return Ok(false);
    };
    match apply(ingress, hub, row, &work).await {
        Err(Handled::Refused(reason)) => {
            tracing::warn!(repo=%row.repo,issue=row.issue,%reason,"deferred Ready refused")
        }
        other => other?,
    }
    cursor.advance(hub).await?;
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
