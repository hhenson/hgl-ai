//! Signed notices of a push that were answered 502 or 503 (hgl-ai#7278). Forgejo does
//! not send one again by itself, and only such a notice gives a push its signed
//! evidence. So the adaptor keeps it and tries it again itself. The answer stays the
//! failure: the notice is in memory only, and a restart loses it.
use super::normalize::Delivery;
use super::turns::{Turn, Turns};
use super::{ForgejoForge, Ingress, read::pause, record_delivery};
use crate::fact::digest;
use axum::http::StatusCode;
use futures::stream::{FuturesUnordered, StreamExt};
use hgl_ai_kit::Time;
use serde_json::Value;
use std::sync::Arc;

/// The repository, the pull request and the digest of the notice. The order in which
/// notices come or end says nothing of the order of their pushes, so each is kept until
/// it is taken itself or its time is over.
type Item = (String, u64, String);

#[derive(Clone)]
pub(super) struct Row {
    payload: Arc<Value>,
    until: Time,
}

pub(super) type Kept = Turns<Item, Row>;

fn passing(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE | StatusCode::LOCKED
    )
}

impl Ingress {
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
        let payload = Arc::new(payload);
        self.kept.put(item, Row { payload, until });
    }

    async fn resend(&self, item: Item) {
        let (name, number, _) = &item;
        let Some(repo) = self.repos.values().find(|repo| repo.repo == *name) else {
            return;
        };
        let row = self.kept.items().get(&item).map(|turn| turn.value.clone());
        let Some(row) = row else { return };
        // Not one that was taken meanwhile, and then failed when it was sent once more.
        let own = |turn: &Turn<Row>| Arc::ptr_eq(&turn.value.payload, &row.payload);
        let mut failures = 0;
        loop {
            pause(self.hub.as_ref(), 1 << failures).await;
            failures = 5.min(failures + 1);
            if !self.kept.items().get(&item).is_some_and(own) {
                return;
            }
            let result = if self.hub.clock().now() < row.until {
                let notice = Value::clone(&row.payload);
                record_delivery(self, repo, *number, Delivery::Sync, notice).await
            } else {
                tracing::warn!(repo=%name, number, "a kept push notice was given up");
                Ok(())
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
