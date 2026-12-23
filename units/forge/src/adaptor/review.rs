use std::collections::{BTreeMap, BTreeSet};

use crate::fact::{Event, ForgeFact, ReviewVerdict, exact_commit};
use axum::http::StatusCode;
use serde_json::Value;

use super::super::{ForgejoForge, MAX_JSON, MAX_LIST};
use super::normalize::{Normalized, id, string};

const BAD: StatusCode = StatusCode::BAD_REQUEST;
const UPSTREAM: StatusCode = StatusCode::BAD_GATEWAY;
const WHAT: &str = "adaptor pull request review";

// Retain REST evidence even when a row cannot produce a verdict. The
// thread count covers the whole PR, including other reviewers and bots.
#[derive(Default)]
pub(super) enum Evidence {
    #[default]
    Direct,
    Detail(Value),
    All(Vec<Value>),
}

impl Evidence {
    pub(super) fn agrees(&self, counted: &BTreeMap<u64, Value>) -> bool {
        let mut seen = BTreeSet::new();
        let rows = match self {
            Self::Direct => return true,
            Self::Detail(row) => std::slice::from_ref(row),
            Self::All(rows) if rows.len() == counted.len() => rows.as_slice(),
            Self::All(_) => return false,
        };
        rows.iter().all(|row| {
            let Some(id) = row["id"].as_u64() else {
                return false;
            };
            let Some(other) = counted.get(&id) else {
                return false;
            };
            seen.insert(id)
                && row["comments_count"] == other["comments_count"]
                && row["commit_id"] == other["commit_id"]
                && row["state"] == other["state"]
                && row["user"]["id"] == other["user"]["id"]
        })
    }
}

/// The submitted reviews of the PR at `path`. FindReviews paginates only for
/// a positive page number. Page zero gives all visible rows in one bounded
/// response, also when X-Total-Count counts another user's draft that
/// ToPullReviewList hides after the database query. The token's own drafts,
/// and all of them for an admin, are visible as PENDING: nobody has said
/// what they hold.
pub(super) async fn submitted(repo: &ForgejoForge, path: &str) -> crate::Result<Vec<Value>> {
    let rows = repo.get(WHAT, &format!("{path}?page=0"), MAX_LIST).await?;
    let Value::Array(mut rows) = rows else {
        return Err(crate::resp(WHAT, "not a JSON array"));
    };
    rows.retain(|row| row["state"] != "PENDING");
    Ok(rows)
}

pub(super) async fn observe(
    repo: &ForgejoForge,
    pr: u64,
    bot: &str,
    verdict: ReviewVerdict,
    event_type: &str,
    payload: &Value,
) -> Result<Normalized, StatusCode> {
    let sender = &payload["sender"];
    if is_bot(sender, bot) {
        return Ok(Normalized::default());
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
    let event = |review, commit: &str, row: &Value| -> Result<Event, StatusCode> {
        let mut observed = ForgeFact::Review {
            review,
            verdict,
            blocking: None,
        }
        .into_event(&repo.repo, Some(pr), Some(commit))
        .map_err(|_| BAD)?;
        observed.review = Some(row.clone());
        Ok(observed)
    };
    if let (Some(id), Some(commit)) = (review_id, commit) {
        return Ok(Normalized::events(vec![event(id, commit, review)?]));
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
        let mut events = Vec::new();
        if !is_bot(&record["user"], bot) {
            let (id, commit) = recorded_review(&record)?;
            events.push(event(id, commit, &record)?);
        }
        return Ok(Normalized {
            events,
            reviews: Evidence::Detail(record),
        });
    }

    // Forgejo 15's signed body has no review ID. An identical current approval
    // could be a replacement for a deleted one. Treat the delivery as a signal
    // to publish visible submitted records for this reviewer and verdict.
    let records = submitted(repo, &path).await.map_err(|_| UPSTREAM)?;
    let mut ids = BTreeSet::new();
    let mut observed = Vec::new();
    for record in &records {
        if !matches(record) || is_bot(&record["user"], bot) {
            continue;
        }
        let (id, commit) = recorded_review(record)?;
        if !ids.insert(id) {
            return Err(UPSTREAM);
        }
        observed.push(event(id, commit, record)?);
    }
    Ok(Normalized {
        events: observed,
        reviews: Evidence::All(records),
    })
}

fn recorded_review(record: &Value) -> Result<(u64, &str), StatusCode> {
    let id = id(&record["id"]).map_err(|_| UPSTREAM)?;
    let commit = record["commit_id"]
        .as_str()
        .filter(|sha| exact_commit(sha))
        .ok_or(UPSTREAM)?;
    Ok((id, commit))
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
