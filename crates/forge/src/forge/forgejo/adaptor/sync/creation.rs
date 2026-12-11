use std::collections::BTreeMap;

use axum::http::StatusCode;
use hgl_ai_proto::events::forge::exact_commit;
use serde_json::Value;

use crate::forge::forgejo::{ForgejoForge, MAX_JSON, MAX_LIST, PAGE_LIMIT, http};

use super::UPSTREAM;

pub(super) async fn prove_first_push(
    repo: &ForgejoForge<'_>,
    api: &str,
    pr: u64,
    opener: i64,
    pull: &Value,
    head: &str,
) -> Result<(), StatusCode> {
    // The base repo token only reads the configured repository's own feed.
    let full_name = repo.full(&repo.resolved().repo);
    if !pull["head"]["repo"]["full_name"]
        .as_str()
        .is_some_and(|name| name.eq_ignore_ascii_case(&full_name))
    {
        return Err(UPSTREAM);
    }
    let branch = pull["head"]["ref"].as_str().ok_or(UPSTREAM)?;
    let reference = format!("refs/heads/{branch}");
    let number = pr.to_string();
    let activities = activities(repo, api).await?;
    let mut openings = activities.iter().filter(|(_, action)| {
        action["op_type"] == "create_pull_request"
            && action["act_user_id"].as_i64() == Some(opener)
            && action["content"].as_str().is_some_and(|text| {
                serde_json::from_str::<Vec<String>>(text)
                    .ok()
                    .is_some_and(|fields| fields.first() == Some(&number))
            })
    });
    let (&opening, _) = openings.next().ok_or(UPSTREAM)?;
    if openings.next().is_some() {
        return Err(UPSTREAM);
    }

    // The opening activity is recorded after the opening transaction. Look
    // for the first recorded ref transition beyond it and require continuity
    // with the earlier tip. The feed and its IDs are independent of timeline
    // timestamps and of the webhook's live branch lookup.
    let is_ref_activity = |action: &Value| action["ref_name"] == reference;
    let previous = activities
        .range(..opening)
        .rev()
        .map(|(_, action)| action)
        .find(|action| is_ref_activity(action))
        .ok_or(UPSTREAM)?;
    let (_, next) = activities
        .range((
            std::ops::Bound::Excluded(opening),
            std::ops::Bound::Unbounded,
        ))
        .find(|(_, action)| is_ref_activity(action))
        .ok_or(UPSTREAM)?;
    let previous = push(previous).ok_or(UPSTREAM)?;
    let after = push(next).ok_or(UPSTREAM)?;
    let before_head = previous["HeadCommit"]["Sha1"]
        .as_str()
        .filter(|sha| exact_commit(sha));
    let compare = after["CompareURL"]
        .as_str()
        .and_then(|url| url.rsplit_once("/compare/"))
        .and_then(|(_, range)| range.split_once("..."));
    if next["act_user_id"].as_i64() != Some(opener)
        || after["HeadCommit"]["Sha1"] != head
        || !compare.is_some_and(|(before, tip)| {
            before_head == Some(before) && before != head && tip == head
        })
    {
        return Err(UPSTREAM);
    }
    Ok(())
}

fn push(action: &Value) -> Option<Value> {
    if action["op_type"] != "commit_repo" {
        return None;
    }
    serde_json::from_str(action["content"].as_str()?).ok()
}

async fn activities(
    repo: &ForgejoForge<'_>,
    api: &str,
) -> Result<BTreeMap<u64, Value>, StatusCode> {
    // Forgejo's activity endpoint uses numbered pages with X-Total-Count.
    let mut rows = BTreeMap::new();
    let mut bytes = 0usize;
    let mut expected = None;
    for page in 1..=http::MAX_PAGES {
        let url = repo.url(&format!(
            "{api}/activities/feeds?page={page}&limit={PAGE_LIMIT}"
        ));
        let reply = repo
            .fetch(&url, http::JSON, MAX_JSON, "adaptor PR creation activity")
            .await
            .map_err(|_| UPSTREAM)?
            .ok_or(UPSTREAM)?;
        let total = reply
            .header("x-total-count")
            .and_then(|count| count.parse::<usize>().ok())
            .ok_or(UPSTREAM)?;
        bytes = bytes.saturating_add(reply.body.len());
        if bytes > MAX_LIST || expected.replace(total).is_some_and(|old| old != total) {
            return Err(UPSTREAM);
        }
        let page: Vec<Value> = serde_json::from_str(&reply.body).map_err(|_| UPSTREAM)?;
        if page.is_empty() && rows.len() < total {
            return Err(UPSTREAM);
        }
        for row in page {
            let id = row["id"].as_u64().filter(|id| *id > 0).ok_or(UPSTREAM)?;
            if rows.insert(id, row).is_some() {
                return Err(UPSTREAM);
            }
        }
        if rows.len() == total {
            return Ok(rows);
        }
        if rows.len() > total {
            return Err(UPSTREAM);
        }
    }
    Err(UPSTREAM)
}
