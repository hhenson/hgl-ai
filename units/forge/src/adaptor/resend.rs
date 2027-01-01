//! Signed notices of a push that were answered 502 or 503 (hgl-ai#7278). Forgejo does
//! not send one again by itself, and only such a notice gives a push its signed
//! evidence. So the adaptor keeps it and tries it again itself. The answer stays the
//! failure. Push notices expire in memory. A deletion has no other source, so
//! the hub keeps its identifiers until the recorder has taken it.
use super::normalize::Delivery;
use super::turns::{Turn, Turns};
use super::{ForgejoForge, Ingress, read::pause, record_delivery};
use crate::fact::digest;
use axum::http::StatusCode;
use futures::stream::{FuturesUnordered, StreamExt};
use hgl_ai_kit::Time;
use hgl_ai_kit::redact::redact;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;

const DELETED: &str = "doc.forge.deletion.";

#[derive(Serialize, Deserialize, Clone)]
pub(super) struct Deletion {
    pub full: String,
    pub number: u64,
    pub comment: u64,
    pub pull: bool,
}

impl Deletion {
    fn key(&self) -> String {
        format!("{DELETED}{}", digest(self))
    }
    fn payload(&self) -> Value {
        json!({"repository":{"full_name":self.full},"issue":{"number":self.number},
        "action":"deleted","is_pull":self.pull,"comment":{"id":self.comment}})
    }
}

pub(super) async fn load(ingress: &Ingress) -> crate::Result<()> {
    for key in ingress.list(DELETED).await? {
        let Some(doc) = ingress.get(&key).await? else {
            continue;
        };
        let deletion: Deletion = serde_json::from_value(doc.value)
            .map_err(|_| crate::invalid(format!("invalid deletion {key}")))?;
        if deletion.key() != key {
            return Err(crate::invalid(format!("wrong deletion {key}")));
        }
        if let Some(repo) = ingress.repos.get(&deletion.full.to_ascii_lowercase()) {
            ingress.queue_deletion(repo, deletion);
        } else {
            tracing::warn!(repo=%deletion.full,number=deletion.number,comment=deletion.comment,"repository unavailable for saved deletion");
        }
    }
    Ok(())
}

/// The repository, the pull request and the digest of the notice. The order in which
/// notices come or end says nothing of the order of their pushes, so each is kept until
/// it is taken itself or its time is over.
type Item = (String, u64, String);

pub(super) enum Notice {
    Push { payload: Value, until: Time },
    Delete(Deletion),
}

pub(super) type Kept = Turns<Item, Arc<Notice>>;

fn passing(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE | StatusCode::LOCKED
    )
}

impl Ingress {
    fn queue_deletion(&self, repo: &ForgejoForge, deletion: Deletion) {
        self.kept.put(
            (repo.repo.clone(), deletion.number, deletion.key()),
            Arc::new(Notice::Delete(deletion)),
        );
    }

    async fn retain(&self, d: &Deletion) {
        if let Err(error) = super::missed::create(self.hub.as_ref(), &d.key(), json!(d)).await {
            tracing::error!(repo=%d.full,number=d.number,comment=d.comment,error=%redact(&error.to_string()),"could only keep deletion in memory");
        }
    }

    pub(super) async fn retry_deletion(
        &self,
        repo: &ForgejoForge,
        d: Deletion,
        status: StatusCode,
    ) {
        tracing::warn!(repo=%d.full,number=d.number,comment=d.comment,%status,"retrying signed deletion");
        self.retain(&d).await;
        self.queue_deletion(repo, d);
    }

    /// After the first try of a signed push notice.
    pub(super) fn tried(
        &self,
        repo: &ForgejoForge,
        number: u64,
        payload: Value,
        result: Result<(), StatusCode>,
    ) {
        let item = (repo.repo.clone(), number, digest(&payload));
        let Err(status) = result else {
            self.kept.items().remove(&item);
            return;
        };
        if !passing(status) {
            return;
        }
        tracing::warn!(repo=%repo.repo, number, status = status.as_u16(),
            "a push notice is kept and tried again");
        let seconds = self.refusals.figures().unproved_s;
        let until = self.hub.clock().now() + chrono::Duration::seconds(seconds.into());
        self.kept
            .put(item, Arc::new(Notice::Push { payload, until }));
    }

    async fn resend(&self, item: Item) {
        let (name, number, _) = &item;
        let Some(repo) = self.repos.values().find(|repo| repo.repo == *name) else {
            return;
        };
        let row = self.kept.items().get(&item).map(|turn| turn.value.clone());
        let Some(row) = row else { return };
        // Not one that was taken meanwhile, and then failed when it was sent once more.
        let own = |turn: &Turn<Arc<Notice>>| Arc::ptr_eq(&turn.value, &row);
        let mut failures = 0;
        loop {
            pause(self.hub.as_ref(), 1 << failures).await;
            failures = 5.min(failures + 1);
            if !self.kept.items().get(&item).is_some_and(own) {
                return;
            }
            let live = self.rules.get(|f| &f.events);
            let subscriptions = live.as_deref().unwrap_or(&self.subscriptions);
            let result = match row.as_ref() {
                Notice::Delete(d) => {
                    let delivery = Delivery::Comment { pull: d.pull };
                    if record_delivery(self, repo, *number, delivery, d.payload(), subscriptions)
                        .await
                        .is_err()
                    {
                        self.retain(d).await;
                        continue;
                    }
                    let hub = self.hub.as_ref();
                    let key = d.key();
                    let removed = match hub.doc_get(&key).await {
                        Ok(Some(doc)) => hub.doc_delete(&key, doc.revision).await,
                        Ok(None) => Ok(()),
                        Err(error) => Err(error),
                    };
                    if let Err(error) = removed {
                        tracing::warn!(repo=%name,number,comment=d.comment,error=%redact(&error.to_string()),"could not retire deletion");
                        continue;
                    }
                    Ok(())
                }
                Notice::Push { payload, until } if self.hub.clock().now() < *until => {
                    record_delivery(
                        self,
                        repo,
                        *number,
                        Delivery::Sync,
                        payload.clone(),
                        subscriptions,
                    )
                    .await
                }
                Notice::Push { .. } => {
                    tracing::warn!(repo=%name,number,"a kept push notice was given up");
                    Ok(())
                }
            };
            if !result.is_err_and(passing) {
                let mut items = self.kept.items();
                if items.get(&item).is_some_and(own) {
                    items.remove(&item);
                }
                return;
            }
        }
    }
}

pub(super) async fn work(ingress: Arc<Ingress>) {
    let mut running = FuturesUnordered::new();
    loop {
        tokio::select! {
            item = ingress.kept.next() => running.push(ingress.resend(item)),
            Some(()) = running.next() => (),
        }
    }
}
