//! Verify history outside the PR lock. A scan, delivery or Ready that changes
//! the cursor while the feed is being read wins over this observation.
use super::{ForgejoForge, Outcome, lookup_error, order, put, state_key, sync};
use crate::adaptor::Ingress;
use hgl_ai_kit::About;
use serde_json::json;
use std::sync::Arc;

pub(in crate::adaptor) async fn work(ingress: Arc<Ingress>) {
    loop {
        once(&ingress).await;
    }
}

pub(in crate::adaptor) async fn once(ingress: &Ingress) {
    let target = ingress.anchors.next().await;
    let (name, pr) = &target;
    let Some(repo) = ingress.repos.values().find(|repo| repo.repo == *name) else {
        ingress.anchors.items().remove(&target);
        return;
    };
    let result = refresh(ingress, repo, *pr).await;
    ingress.anchors.items().remove(&target);
    match result {
        Ok(true) => ingress.anchors.put(target, ()),
        Ok(false) => (),
        Err(status) => tracing::warn!(repo=%name, pr, %status, "could not refresh branch history"),
    }
}

// Revisit a changed cursor, and catch up with rows that arrived during
// a long first walk. Periodic PR reads retry unavailable histories.
async fn refresh(ingress: &Ingress, repo: &ForgejoForge, pr: u64) -> Outcome<bool> {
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
    let Some(head) = crate::sha_at(&doc.value, "/open_head") else {
        return Ok(false);
    };
    let mut seen = order::progress(&doc.value)?;
    // The next binding still needs to replay these visits.
    if seen.has_gap() || seen.needs_sync {
        return Ok(false);
    }
    let pull = repo
        .pr_value(&repo.repo, pr, crate::MAX_JSON)
        .await
        .map_err(|_| axum::http::StatusCode::BAD_GATEWAY)?;
    if pull["number"] != pr
        || pull["state"] != "open"
        || pull["head"]["sha"] != head
        || !sync::local_head(repo, &pull)
    {
        return Ok(false);
    }
    let position = sync::current_position(repo, pr, &pull, &seen, false, None).await?;
    if position.anchor == seen.anchor {
        return Ok(false);
    }
    let cold = seen.anchor.is_none();
    if doc.value.get("progress").is_some() {
        seen.anchor = position.anchor;
        doc.value["progress"] = json!(seen);
    } else {
        // A scan alone must not enable claim tracking or spend a push.
        doc.value["anchor"] = json!(position.anchor);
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
