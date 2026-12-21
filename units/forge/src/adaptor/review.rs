use std::collections::BTreeSet;

use crate::fact::{ReviewVerdict, exact_commit};
use axum::http::StatusCode;
use serde_json::Value;

use super::super::{ForgejoForge, MAX_JSON, MAX_LIST};
use super::normalize::{id, string};

const BAD: StatusCode = StatusCode::BAD_REQUEST;
const UPSTREAM: StatusCode = StatusCode::BAD_GATEWAY;
const WHAT: &str = "adaptor pull request review";

pub(super) async fn observe(
    repo: &ForgejoForge,
    pr: u64,
    bot: &str,
    verdict: ReviewVerdict,
    event_type: &str,
    payload: &Value,
) -> Result<Vec<(u64, String, Value)>, StatusCode> {
    let sender = &payload["sender"];
    if is_bot(sender, bot) {
        return Ok(Vec::new());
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
        return Ok(vec![(id, commit.to_owned(), review.clone())]);
    }

    let state = state(verdict);
    let matches = |record: &Value| {
        record["user"]["id"].as_u64() == Some(reviewer)
            && record["state"] == state
            && commit.is_none_or(|commit| record["commit_id"] == commit)
    };

    let api = repo.repo_api(&repo.repo).map_err(|_| UPSTREAM)?;
    let path = format!("{api}/pulls/{pr}/reviews");
    if let Some(id) = review_id {
        let record = repo
            .get(WHAT, &format!("{path}/{id}"), MAX_JSON)
            .await
            .map_err(|_| UPSTREAM)?;
        if record["id"].as_u64() != Some(id) || !matches(&record) {
            return Err(UPSTREAM);
        }
        return if is_bot(&record["user"], bot) {
            Ok(Vec::new())
        } else {
            Ok(vec![recorded_review(&record)?])
        };
    }

    // Forgejo 15's signed body has no review ID. An identical current approval
    // could be a replacement for a deleted one. Treat the delivery as a signal
    // to publish visible submitted records for this reviewer and verdict.
    // FindReviews paginates only for a positive page number. Page zero gives
    // all visible rows in one bounded response, including when X-Total-Count
    // counts drafts hidden by ToPullReviewList after the database query.
    let records = repo
        .get(WHAT, &format!("{path}?page=0"), MAX_LIST)
        .await
        .map_err(|_| UPSTREAM)?;
    let mut ids = BTreeSet::new();
    let mut observed = Vec::new();
    for record in records.as_array().ok_or(UPSTREAM)? {
        if !matches(record) || is_bot(&record["user"], bot) {
            continue;
        }
        let (id, commit, row) = recorded_review(record)?;
        if !ids.insert(id) {
            return Err(UPSTREAM);
        }
        observed.push((id, commit, row));
    }
    Ok(observed)
}

fn recorded_review(record: &Value) -> Result<(u64, String, Value), StatusCode> {
    let id = id(&record["id"]).map_err(|_| UPSTREAM)?;
    let commit = record["commit_id"]
        .as_str()
        .filter(|sha| exact_commit(sha))
        .ok_or(UPSTREAM)?;
    Ok((id, commit.to_owned(), record.clone()))
}

fn delivered_commit(value: &Value) -> Result<Option<&str>, StatusCode> {
    if value.is_null() || value == "" {
        return Ok(None);
    }
    let commit = string(value)?;
    exact_commit(commit).then_some(Some(commit)).ok_or(BAD)
}

pub(super) fn state(verdict: ReviewVerdict) -> &'static str {
    match verdict {
        ReviewVerdict::Approved => "APPROVED",
        ReviewVerdict::ChangesRequested => "REQUEST_CHANGES",
        ReviewVerdict::Commented => "COMMENT",
    }
}

pub(super) fn is_bot(user: &Value, configured: &str) -> bool {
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
