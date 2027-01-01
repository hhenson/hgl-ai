//! Verify history outside the PR lock. A scan, delivery or Ready that changes
//! the cursor while the feed is being read wins over this observation.
use super::{ForgejoForge, lookup_error, order, put, state_key, sync};
use crate::adaptor::{Ingress, sync::Unplaced};
use axum::http::StatusCode;
use hgl_ai_kit::About;
use serde_json::json;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

type Target = (String, u64);

// One worker keeps the current PR at the front until it finishes.
// Catch-up passes and retries join behind every PR already waiting.
#[derive(Default)]
pub(in crate::adaptor) struct Queue {
    state: Mutex<State>,
    wake: Notify,
}

#[derive(Default)]
struct State {
    pending: VecDeque<Target>,
    failed: BTreeMap<Target, Unplaced>,
}

impl Queue {
    pub(in crate::adaptor) fn put(&self, target: Target) {
        let mut state = self.state.lock().unwrap();
        if !state.pending.contains(&target) {
            state.pending.push_back(target);
            self.wake.notify_one();
        }
    }

    async fn next(&self) -> Target {
        loop {
            if let Some(target) = self.state.lock().unwrap().pending.front().cloned() {
                return target;
            }
            self.wake.notified().await;
        }
    }

    fn finish(&self, result: Result<bool, Unplaced>) {
        let mut state = self.state.lock().unwrap();
        let target = state.pending.pop_front().expect("current history read");
        state.failed.remove(&target);
        match result {
            Ok(true) => state.pending.push_back(target),
            Ok(false) => (),
            Err(failure) => {
                tracing::warn!(repo=%target.0, pr=target.1, ?failure, "could not refresh branch history");
                state.failed.insert(target, failure);
            }
        }
    }

    // Scheduling a retry does not answer the last failed read. Deliver
    // that result once, even if a periodic read already queued its retry.
    pub(in crate::adaptor) fn waiting(&self, target: Target) -> Result<bool, Unplaced> {
        let mut state = self.state.lock().unwrap();
        let pending = state.pending.contains(&target);
        if let Some(failure) = state.failed.remove(&target) {
            if !pending {
                state.pending.push_back(target);
                self.wake.notify_one();
            }
            return Err(failure);
        }
        Ok(pending)
    }
}

pub(in crate::adaptor) async fn work(ingress: Arc<Ingress>) {
    loop {
        once(&ingress).await;
    }
}

pub(in crate::adaptor) async fn once(ingress: &Ingress) {
    let target = ingress.anchors.next().await;
    let (name, pr) = &target;
    let result = match ingress.repos.values().find(|repo| repo.repo == *name) {
        Some(repo) => refresh(ingress, repo, *pr).await,
        None => Ok(false),
    };
    ingress.anchors.finish(result);
}

// Revisit a changed cursor, and catch up with rows that arrived during
// a long first walk. Periodic PR reads retry unavailable histories.
async fn refresh(ingress: &Ingress, repo: &ForgejoForge, pr: u64) -> Result<bool, Unplaced> {
    let hub = ingress.hub.as_ref();
    let stripe = super::key(&repo.repo, pr);
    let key = state_key(
        &About {
            repo: Some(repo.repo.clone()),
            pr: Some(pr),
            ..Default::default()
        },
        "open",
    );
    let guard = ingress.lock(&stripe).await;
    let Some(mut doc) = hub.doc_get(&key).await.map_err(lookup_error)? else {
        return Ok(false);
    };
    drop(guard);
    // Ready can be waiting for this read before its first publication.
    let head = crate::sha_at(&doc.value, "/open_head");
    if head.is_none() && doc.value["unpublished"] != true {
        return Ok(false);
    }
    let mut seen = order::progress(&doc.value)?;
    let pull = repo
        .pr_value(&repo.repo, pr, crate::MAX_JSON)
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    if pull["number"] != pr || pull["state"] != "open" || !sync::local_head(repo, &pull) {
        return Ok(false);
    }
    let moved = head.is_some_and(|head| pull["head"]["sha"] != head);
    // A first exact observation lives outside Progress until the next
    // move. Even a return to the published head must leave it replayable.
    let observed = doc.value.get("observed_head").is_some();
    let anchor = sync::background_anchor(repo, pr, &pull, &seen, moved, observed).await?;
    if anchor == seen.anchor {
        return Ok(false);
    }
    let cold = seen.anchor.is_none();
    if doc.value.get("progress").is_some() {
        seen.anchor = anchor;
        doc.value["progress"] = json!(seen);
    } else {
        // A scan alone must not enable claim tracking or spend a push.
        doc.value["anchor"] = json!(anchor);
    }
    let _guard = ingress.lock(&stripe).await;
    if hub
        .doc_get(&key)
        .await
        .map_err(lookup_error)?
        .is_none_or(|now| now.revision != doc.revision)
    {
        return Ok(true);
    }
    put(hub, &key, doc.value, Some(doc.revision)).await?;
    Ok(cold)
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn waiting_reads_precede_catch_up_periodic_and_failed_retries() {
    let queue = Queue::default();
    let key = |pr| ("repo".to_owned(), pr);
    for pr in 1..=3 {
        queue.put(key(pr));
    }
    assert_eq!(queue.next().await, key(1));
    queue.finish(Ok(true));
    assert_eq!(queue.next().await, key(2));
    queue.finish(Err(Unplaced::Status(StatusCode::BAD_GATEWAY)));
    // A periodic read can schedule the retry before Ready sees the failure.
    queue.put(key(2));
    assert_eq!(
        queue.waiting(key(2)),
        Err(Unplaced::Status(StatusCode::BAD_GATEWAY))
    );
    assert_eq!(queue.waiting(key(2)), Ok(true));
    queue.put(key(1));
    assert_eq!(queue.next().await, key(3));
    queue.finish(Ok(false));
    assert_eq!(queue.next().await, key(1));
    queue.finish(Ok(false));
    assert_eq!(queue.next().await, key(2));
    queue.finish(Ok(false));
    assert_eq!(queue.waiting(key(2)), Ok(false));
}
