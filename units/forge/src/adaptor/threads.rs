//! Forgejo line conversations and the blocking count for each observed head.
use super::Delivery;
use crate::{
    ForgejoForge, MAX_JSON, MAX_LIST, Result,
    fact::{Event, ForgeFact, exact_commit},
    http, resp, sha_at,
};
use axum::http::StatusCode;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const WHAT: &str = "review threads";

#[derive(Default)]
struct Counts {
    reviews: BTreeSet<u64>,
    comments: BTreeSet<u64>,
    other: u64,
    bot: BTreeMap<String, u64>,
}

impl Counts {
    fn at(&self, head: &str) -> u64 {
        self.other + self.bot.get(head).copied().unwrap_or_default()
    }

    // A matching login alone cannot exempt a human finding. Forgejo
    // normally supplies no bot flag, so those openers always block.
    fn add(&mut self, first: &Value, configured: &str) -> Result<()> {
        let user = &first["user"];
        let bot = user["is_bot"] == true || user["type"] == "Bot";
        let login = user["login"].as_str().unwrap_or_default();
        if bot && configured.is_empty() {
            return Ok(());
        }
        if !bot || login.strip_suffix("[bot]").unwrap_or(login) != configured {
            self.other += 1;
            return Ok(());
        }
        let body = first["body"].as_str().ok_or_else(incomplete)?;
        let title = body.lines().next().unwrap_or_default();
        if title.contains("![P0 Badge](") || title.contains("![P1 Badge](") {
            let commit = first["original_commit_id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or_else(|| first["commit_id"].as_str())
                .ok_or_else(incomplete)?
                .to_ascii_lowercase();
            if !exact_commit(&commit) {
                return Err(incomplete());
            }
            *self.bot.entry(commit).or_default() += 1;
        }
        Ok(())
    }
}

fn incomplete() -> crate::Error {
    resp(WHAT, "incomplete review or conversation")
}

fn location(row: &Value) -> Result<(String, i64)> {
    let path = row["path"]
        .as_str()
        .filter(|p| !p.is_empty())
        .ok_or_else(incomplete)?;
    let line = |field: &str| {
        row[field]
            .as_i64()
            .filter(|n| *n >= 0)
            .ok_or_else(incomplete)
    };
    let (new, old) = (line("position")?, line("original_position")?);
    Ok((path.into(), if new > 0 { new } else { -old }))
}

async fn read(repo: &ForgejoForge, pr: u64, configured: &str) -> Result<Counts> {
    let api = repo.repo_api(&repo.repo)?;
    let path = format!("{api}/pulls/{pr}/reviews");
    let mut result = Counts::default();
    let mut first = BTreeMap::new();
    let mut budget = MAX_LIST;
    for review in repo.list(WHAT, &path).await? {
        let id = review["id"]
            .as_u64()
            .filter(|n| *n > 0)
            .ok_or_else(incomplete)?;
        result.reviews.insert(id);
        let count = review["comments_count"].as_u64().ok_or_else(incomplete)?;
        if count == 0 {
            continue;
        }
        let url = repo.url(&format!("{path}/{id}/comments"));
        let reply = repo
            .fetch(&url, http::JSON, MAX_JSON.min(budget), WHAT)
            .await?
            .ok_or_else(incomplete)?;
        budget = budget
            .checked_sub(reply.body.len())
            .ok_or_else(incomplete)?;
        let rows: Vec<Value> = serde_json::from_str(&reply.body).map_err(|_| incomplete())?;
        if rows.len() as u64 != count {
            return Err(incomplete());
        }
        for row in rows {
            let id = row["id"]
                .as_u64()
                .filter(|n| *n > 0)
                .ok_or_else(incomplete)?;
            if !result.comments.insert(id) {
                return Err(incomplete());
            }
            // Replies in other reviews share the path and signed line.
            // Neither review order nor array order proves who opened it.
            let key = location(&row)?;
            if first.get(&key).is_none_or(|(prior, _)| id < *prior) {
                first.insert(key, (id, row));
            }
        }
    }
    // Only a v3 resolution record can close a conversation. Forgejo's
    // resolver and v2 dispositions provide no such evidence.
    for (_, opener) in first.into_values() {
        result.add(&opener, configured)?;
    }
    Ok(result)
}

pub(super) async fn observe(
    repo: &ForgejoForge,
    kind: Delivery,
    payload: &Value,
    configured: &str,
    facts: &mut Vec<Event>,
) -> std::result::Result<(), StatusCode> {
    let pr = kind.number(payload)?;
    let upstream = StatusCode::BAD_GATEWAY;
    let current;
    let pull = match kind {
        Delivery::PullRequest | Delivery::PullLabel => &payload["pull_request"],
        Delivery::Review(_) | Delivery::Threads | Delivery::Comment { pull: true } => {
            current = repo.pr_value(&repo.repo, pr, MAX_JSON).await.ok();
            current
                .as_ref()
                .filter(|row| row["number"] == pr)
                .unwrap_or(&payload["pull_request"])
        }
        _ => return Ok(()),
    };
    let head = if pull["state"] == "closed" {
        None
    } else {
        sha_at(pull, "/head/sha")
    };
    if head.is_none()
        && facts
            .iter()
            .all(|e| !matches!(e.forge, ForgeFact::Review { .. }))
    {
        if matches!(kind, Delivery::Threads | Delivery::Review(_)) && pull["state"] != "closed" {
            return Err(upstream);
        }
        return Ok(());
    }
    // A list that does not yet contain a just-delivered review cannot
    // prove zero blockers, even when its own page totals agree.
    let counts = read(repo, pr, configured).await.ok().filter(|c| {
        if matches!(kind, Delivery::Threads)
            && let Some(id) = payload["comment"]["id"].as_u64()
        {
            let expected = payload["action"] != "deleted";
            if c.comments.contains(&id) != expected {
                return false;
            }
        }
        payload["review"]["id"]
            .as_u64()
            .is_none_or(|id| c.reviews.contains(&id))
            && facts.iter().all(|e| match e.forge {
                ForgeFact::Review { review, .. } => c.reviews.contains(&review),
                _ => true,
            })
    });
    for event in facts.iter_mut() {
        let count = counts
            .as_ref()
            .zip(event.commit.as_deref())
            .map(|(c, h)| c.at(h));
        match &mut event.forge {
            ForgeFact::Review { blocking, .. } => *blocking = count,
            ForgeFact::PullRequestSynchronized { .. } => event.push_blocking = count,
            _ => (),
        }
    }
    // A delayed review names its own revision. Refresh the current head
    // separately, even when the immutable review already has a receipt.
    if let Some(head) = head {
        let fact = ForgeFact::ReviewThreads {
            blocking: counts.map(|c| c.at(head)),
        };
        facts.push(
            fact.into_event(&repo.repo, Some(pr), Some(head))
                .map_err(|_| upstream)?,
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests;
