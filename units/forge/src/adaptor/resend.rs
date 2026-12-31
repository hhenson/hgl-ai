//! Signed notices of a push that were answered 502 or 503 (hgl-ai#7278). Forgejo does
//! not send one again by itself, and only such a notice gives a push its signed
//! evidence. So the adaptor keeps it and tries it again itself. The answer stays the
//! failure: the notice is in memory only, and a restart loses it.
use super::normalize::Delivery;
use super::{ForgejoForge, Ingress, read::pause, record_delivery};
use axum::http::StatusCode;
use futures::stream::{FuturesUnordered, StreamExt};
use hgl_ai_kit::Time;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::Notify;

type Item = (String, u64);

/// The newest of each pull request: an older one proves nothing more.
#[derive(Default)]
pub(super) struct Kept {
    rows: Mutex<BTreeMap<Item, Row>>,
    wake: Notify,
}

struct Row {
    payload: Arc<Value>,
    until: Time,
    taken: bool,
}

fn passing(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE | StatusCode::LOCKED
    )
}

impl Kept {
    fn rows(&self) -> MutexGuard<'_, BTreeMap<Item, Row>> {
        self.rows.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn take(&self) -> Option<Item> {
        let mut rows = self.rows();
        let (item, row) = rows.iter_mut().find(|(_, row)| !row.taken)?;
        row.taken = true;
        Some(item.clone())
    }

    async fn next(&self) -> Item {
        loop {
            if let Some(item) = self.take() {
                return item;
            }
            self.wake.notified().await;
        }
    }

    fn payload(&self, item: &Item, now: Time) -> Option<Arc<Value>> {
        let mut rows = self.rows();
        if rows.get(item).is_some_and(|row| now >= row.until) {
            rows.remove(item);
            tracing::warn!(repo=%item.0, number=item.1, "a kept push notice was given up");
        }
        rows.get(item).map(|row| row.payload.clone())
    }

    /// This one is done with, unless a newer one has come.
    fn end(&self, item: &Item, payload: &Arc<Value>) {
        let mut rows = self.rows();
        if rows
            .get(item)
            .is_some_and(|row| Arc::ptr_eq(&row.payload, payload))
        {
            rows.remove(item);
        }
    }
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
        let item = (repo.repo.clone(), number);
        let mut rows = self.kept.rows();
        let Err(status) = result else {
            rows.remove(&item);
            return;
        };
        if !passing(status) {
            return;
        }
        tracing::warn!(repo=%repo.repo, number, status = status.as_u16(),
            "a push notice is kept and tried again");
        let seconds = self.refusals.figures().unproved_s;
        let until = self.hub.clock().now() + chrono::Duration::seconds(seconds.into());
        let taken = rows.get(&item).is_some_and(|row| row.taken);
        let payload = Arc::new(payload);
        let row = Row {
            payload,
            until,
            taken,
        };
        rows.insert(item, row);
        self.kept.wake.notify_one();
    }

    async fn resend(&self, item: Item) {
        let (name, number) = &item;
        let Some(repo) = self.repos.values().find(|repo| repo.repo == *name) else {
            return;
        };
        let mut failures = 0;
        loop {
            pause(self.hub.as_ref(), 1 << failures).await;
            failures = 5.min(failures + 1);
            let Some(payload) = self.kept.payload(&item, self.hub.clock().now()) else {
                return;
            };
            let notice = Value::clone(&payload);
            let result = record_delivery(self, repo, *number, Delivery::Sync, notice).await;
            if !result.is_err_and(passing) {
                self.kept.end(&item, &payload);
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
