use axum::http::StatusCode;
use hgl_ai_proto::events::forge::{ReviewVerdict, exact_commit};
use serde_json::Value;

use super::super::{ForgejoForge, MAX_JSON};
use super::normalize::{id, string};

const BAD: StatusCode = StatusCode::BAD_REQUEST;
const UPSTREAM: StatusCode = StatusCode::BAD_GATEWAY;
const WHAT: &str = "adaptor pull request review";

pub(super) async fn resolve(
    repo: &ForgejoForge<'_>,
    pr: u64,
    bot: &str,
    verdict: ReviewVerdict,
    event_type: &str,
    payload: &Value,
) -> Result<Option<(u64, String)>, StatusCode> {
    let sender = &payload["sender"];
    if is_bot(sender, bot) {
        return Ok(None);
    }
    let reviewer = id(&sender["id"])?;
    let review = &payload["review"];
    if !review.is_object() || review["type"] != event_type {
        return Err(BAD);
    }
    let review_id = review.get("id").map(id).transpose()?;
    let top_commit = delivered_commit(&payload["commit_id"])?;
    let review_commit = delivered_commit(&review["commit_id"])?;
    if top_commit
        .zip(review_commit)
        .is_some_and(|(lhs, rhs)| lhs != rhs)
    {
        return Err(BAD);
    }
    let commit = top_commit.or(review_commit);
    if let (Some(id), Some(commit)) = (review_id, commit) {
        return Ok(Some((id, commit.to_owned())));
    }

    let state = match verdict {
        ReviewVerdict::Approved => "APPROVED",
        ReviewVerdict::ChangesRequested => "REQUEST_CHANGES",
        ReviewVerdict::Commented => "COMMENT",
    };
    let body = review.get("content").map(string).transpose()?;
    let matches = |record: &Value| {
        record["user"]["id"].as_u64() == Some(reviewer)
            && record["state"] == state
            && body.is_none_or(|body| record["body"] == body)
            && commit.is_none_or(|commit| record["commit_id"] == commit)
    };

    let api = repo.repo_api(&repo.resolved().repo).map_err(|_| UPSTREAM)?;
    let path = format!("{api}/pulls/{pr}/reviews");
    let id = if let Some(id) = review_id {
        id
    } else {
        // Forgejo 15 sends a reviewer, verdict and content, with no review ID.
        // Require one matching record. Neither list order nor the live PR head
        // identifies the review when matching records overlap.
        if body.is_none() {
            return Err(BAD);
        }
        let records = repo.list(WHAT, &path).await.map_err(|_| UPSTREAM)?;
        let mut candidates = records.iter().filter(|record| matches(record));
        let found = candidates.next().ok_or(UPSTREAM)?;
        if candidates.next().is_some() {
            return Err(UPSTREAM);
        }
        id(&found["id"]).map_err(|_| UPSTREAM)?
    };
    let record = repo
        .get(WHAT, &format!("{path}/{id}"), MAX_JSON)
        .await
        .map_err(|_| UPSTREAM)?;
    if record["id"].as_u64() != Some(id) || !matches(&record) {
        return Err(UPSTREAM);
    }
    if is_bot(&record["user"], bot) {
        return Ok(None);
    }
    let commit = record["commit_id"]
        .as_str()
        .filter(|sha| exact_commit(sha))
        .ok_or(UPSTREAM)?;
    Ok(Some((id, commit.to_owned())))
}

fn delivered_commit(value: &Value) -> Result<Option<&str>, StatusCode> {
    if value.is_null() || value == "" {
        return Ok(None);
    }
    let commit = string(value)?;
    exact_commit(commit).then_some(Some(commit)).ok_or(BAD)
}

fn is_bot(user: &Value, configured: &str) -> bool {
    user["is_bot"] == true
        || user["type"]
            .as_str()
            .is_some_and(|kind| kind.eq_ignore_ascii_case("bot"))
        || user["id"].as_i64().is_some_and(|id| id < 0)
        || user["login"].as_str().is_some_and(|login| {
            let login = login.to_ascii_lowercase();
            login.ends_with("[bot]") || login.eq_ignore_ascii_case(configured)
        })
}
