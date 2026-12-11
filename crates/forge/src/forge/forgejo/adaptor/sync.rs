use std::collections::BTreeSet;

use axum::http::StatusCode;
use hgl_ai_proto::events::forge::exact_commit;
use serde::Deserialize;

use super::super::{ForgejoForge, MAX_LIST};
use super::normalize::id;

const UPSTREAM: StatusCode = StatusCode::BAD_GATEWAY;

#[derive(Deserialize)]
struct Push {
    is_force_push: bool,
    commit_ids: Vec<String>,
}

pub(super) async fn observe(
    repo: &ForgejoForge<'_>,
    pr: u64,
) -> Result<Vec<(u64, String)>, StatusCode> {
    let api = repo.repo_api(&repo.resolved().repo).map_err(|_| UPSTREAM)?;
    // A synchronized delivery contains a live snapshot of the branch. Forgejo
    // records the actual push in a timeline entry before it sends the webhook.
    // Page zero asks for the full visible timeline, bounded by MAX_LIST.
    let timeline = repo
        .get(
            "adaptor PR push timeline",
            &format!("{api}/issues/{pr}/timeline?page=0"),
            MAX_LIST,
        )
        .await
        .map_err(|_| UPSTREAM)?;
    if timeline.is_null() {
        return Ok(Vec::new());
    }
    let mut ids = BTreeSet::new();
    let mut observed = Vec::new();
    for row in timeline.as_array().ok_or(UPSTREAM)? {
        if row["type"] != "pull_push" {
            continue;
        }
        let id = id(&row["id"]).map_err(|_| UPSTREAM)?;
        let body = row["body"].as_str().ok_or(UPSTREAM)?;
        let push: Push = serde_json::from_str(body).map_err(|_| UPSTREAM)?;
        if !ids.insert(id) || (push.is_force_push && push.commit_ids.len() != 2) {
            return Err(UPSTREAM);
        }
        // A force push records [before, after]; a normal push records the
        // commits oldest first. An empty range gives no exact commit evidence.
        if let Some(head) = push.commit_ids.into_iter().last() {
            if !exact_commit(&head) {
                return Err(UPSTREAM);
            }
            observed.push((id, head));
        }
    }
    Ok(observed)
}
