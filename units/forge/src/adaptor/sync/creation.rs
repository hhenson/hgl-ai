use axum::http::StatusCode;
use serde_json::Value;

use crate::{ForgejoForge, MAX_JSON, MAX_LIST, PAGE_LIMIT, http, sha_at};

use super::{Target, UPSTREAM};

struct History {
    initial: String,
    updates: Vec<Value>,
}

pub(in crate::adaptor) async fn opening_head(
    repo: &ForgejoForge,
    pr: u64,
    pull: &Value,
) -> Result<String, StatusCode> {
    let api = repo.repo_api(&repo.repo).map_err(|_| UPSTREAM)?;
    let opener = super::actor(&pull["user"]).ok_or(UPSTREAM)?;
    Ok(history(repo, &api, pr, opener, pull).await?.initial)
}

pub(super) async fn prove_first_push(
    repo: &ForgejoForge,
    api: &str,
    pr: u64,
    opener: i64,
    pull: &Value,
    head: &str,
) -> Result<(), StatusCode> {
    let history = history(repo, api, pr, opener, pull).await?;
    let first = history.updates.first().ok_or(UPSTREAM)?;
    if first["act_user_id"].as_i64() != Some(opener) || transition(first, &history.initial)? != head
    {
        return Err(UPSTREAM);
    }
    Ok(())
}

// The live ref can visit B repeatedly while the timeline still ends at
// an earlier B. Match every post-opening ref update, in order, against
// the independent push rows before using the final ID for a binding.
pub(super) async fn prove_current(
    repo: &ForgejoForge,
    api: &str,
    pr: u64,
    opener: i64,
    pull: &Value,
    targets: &[Target],
    progress: &super::Progress,
) -> Result<Option<u64>, StatusCode> {
    let History { initial, updates } = history(repo, api, pr, opener, pull).await?;
    // Forgejo can include an opening snapshot as the first pull_push.
    // An empty range occupies a row but supplies no target.
    let targets = match targets {
        [opening, rest @ ..]
            if rest.len() == updates.len()
                && opening.head.as_ref().is_none_or(|head| head == &initial) =>
        {
            rest
        }
        rows if rows.len() == updates.len() => rows,
        _ => return Err(UPSTREAM),
    };
    let mut tip = initial;
    let mut visits = 0;
    let mut pending = progress.moves.as_slice();
    // A legacy cursor may name a later publication than the original
    // opening. Never count the opening itself as a pending ref move.
    let mut indexed = progress.indexed.clone();
    let mut first = true;
    for (action, target) in updates.iter().zip(targets) {
        // Only the first transition beyond the saved position can
        // explain a revision at the preceding head without a return.
        // A same-second edit needs provider order from the timeline.
        if first && target.id > progress.through {
            first = false;
            if let Some(&at) = progress.revisions.get(&tip)
                && (at < target.created
                    || (at == target.created && target.title_change == Some(at)))
            {
                indexed.remove(&tip);
            }
        }
        tip = transition(action, &tip)?;
        if target.head.as_ref().is_some_and(|head| head != &tip) {
            return Err(UPSTREAM);
        }
        // The ref transition supplies the target even if the timeline
        // range was empty. It still counts as a visit in the gap.
        if target.id > progress.through {
            indexed.remove(&tip);
            if pull["head"]["sha"] == tip {
                visits += 1;
            }
            if let Some((next, rest)) = pending.split_first()
                && next == &tip
            {
                pending = rest;
            }
        }
    }
    if pull["head"]["sha"] != tip {
        return Err(UPSTREAM);
    }
    if !indexed.is_empty() || !pending.is_empty() || !progress.identifies_visit(&tip, visits) {
        return Ok(None);
    }
    Ok(Some(updates.len() as u64))
}

// The PR was read before the feed. Only an update to the observed head
// can bound its position. Retain the full length separately to tell if
// the feed advanced between live reads.
pub(in crate::adaptor) async fn activity_position(
    repo: &ForgejoForge,
    pr: u64,
    pull: &Value,
) -> Result<(u64, u64), StatusCode> {
    let api = repo.repo_api(&repo.repo).map_err(|_| UPSTREAM)?;
    let opener = super::actor(&pull["user"]).ok_or(UPSTREAM)?;
    let History { initial, updates } = history(repo, &api, pr, opener, pull).await?;
    let mut tip = initial;
    let mut position = 0;
    for (index, action) in updates.iter().enumerate() {
        tip = transition(action, &tip)?;
        if pull["head"]["sha"] == tip {
            position = index as u64 + 1;
        }
    }
    Ok((position, updates.len() as u64))
}

fn transition(action: &Value, previous: &str) -> Result<String, StatusCode> {
    let after = push(action).ok_or(UPSTREAM)?;
    let head = sha_at(&after, "/HeadCommit/Sha1").ok_or(UPSTREAM)?;
    let compare = after["CompareURL"]
        .as_str()
        .and_then(|url| url.rsplit_once("/compare/"))
        .and_then(|(_, range)| range.split_once("..."));
    if head == previous || compare != Some((previous, head)) {
        return Err(UPSTREAM);
    }
    Ok(head.to_owned())
}

fn push(action: &Value) -> Option<Value> {
    if action["op_type"] != "commit_repo" {
        return None;
    }
    serde_json::from_str(action["content"].as_str()?).ok()
}

async fn history(
    repo: &ForgejoForge,
    api: &str,
    pr: u64,
    opener: i64,
    pull: &Value,
) -> Result<History, StatusCode> {
    // The base repo token only reads the configured repository's own feed.
    let full_name = repo.full(&repo.repo);
    if !pull["head"]["repo"]["full_name"]
        .as_str()
        .is_some_and(|name| name.eq_ignore_ascii_case(&full_name))
    {
        return Err(UPSTREAM);
    }
    let branch = pull["head"]["ref"].as_str().ok_or(UPSTREAM)?;
    let reference = format!("refs/heads/{branch}");
    let number = pr.to_string();
    // Read the newest-first feed through the last ref activity before
    // creation. Reject shifted pages instead of counting a move twice.
    let mut updates = Vec::new();
    let mut opened = false;
    let mut last_id = None;
    let mut count = 0;
    let mut bytes = 0usize;
    let mut expected = None;
    for page in 1..=http::MAX_PAGES {
        let url = repo.url(&format!(
            "{api}/activities/feeds?page={page}&limit={PAGE_LIMIT}"
        ));
        let reply = repo
            .fetch(&url, http::JSON, MAX_JSON, "adaptor PR ref activity")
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
        count += page.len();
        if page.is_empty() || count > total {
            return Err(UPSTREAM);
        }
        for row in page {
            let id = row["id"].as_u64().filter(|id| *id > 0).ok_or(UPSTREAM)?;
            if last_id.replace(id).is_some_and(|last| last <= id) {
                return Err(UPSTREAM);
            }
            if row["op_type"] == "create_pull_request"
                && row["act_user_id"].as_i64() == Some(opener)
                && row["content"].as_str().is_some_and(|text| {
                    serde_json::from_str::<Vec<String>>(text)
                        .ok()
                        .is_some_and(|fields| fields.first() == Some(&number))
                })
            {
                if opened {
                    return Err(UPSTREAM);
                }
                opened = true;
            } else if row["ref_name"] == reference {
                if opened {
                    let prior = push(&row).ok_or(UPSTREAM)?;
                    let initial = sha_at(&prior, "/HeadCommit/Sha1")
                        .ok_or(UPSTREAM)?
                        .to_owned();
                    updates.reverse();
                    return Ok(History { initial, updates });
                }
                updates.push(row);
            }
        }
        if count == total {
            break;
        }
    }
    Err(UPSTREAM)
}
