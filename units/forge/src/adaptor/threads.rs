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
    reviews: BTreeMap<u64, Value>,
    comments: BTreeSet<u64>,
    other: u64,
    bot: BTreeMap<String, u64>,
}

impl Counts {
    fn at(&self, head: &str) -> u64 {
        self.other + self.bot.get(head).copied().unwrap_or_default()
    }

    // Compare the signed observation and any page-zero review records
    // against the counted list. Its own totals can agree while it lags.
    fn confirms(&self, kind: Delivery, payload: &Value, facts: &[Event], configured: &str) -> bool {
        if matches!(kind, Delivery::Threads) {
            let Some(id) = payload["comment"]["id"].as_u64().filter(|n| *n > 0) else {
                return false;
            };
            if self.comments.contains(&id) != (payload["action"] != "deleted") {
                return false;
            }
        }
        let signed = &payload["review"];
        if let Some(id) = signed["id"].as_u64() {
            let Some(row) = self.reviews.get(&id) else {
                return false;
            };
            if signed
                .get("comments_count")
                .is_some_and(|n| *n != row["comments_count"])
            {
                return false;
            }
            if let Delivery::Review(verdict) = kind
                && (row
                    .get("state")
                    .is_some_and(|s| *s != super::review::state(verdict))
                    || row["user"]
                        .get("id")
                        .is_some_and(|user| *user != payload["sender"]["id"])
                    || row
                        .get("commit_id")
                        .is_some_and(|sha| !matches_commit(payload, sha)))
            {
                return false;
            }
        } else if let Delivery::Review(verdict) = kind
            && facts.is_empty()
        {
            // Bot verdicts are intentionally omitted. Still require a
            // visible matching review before accepting a clean count.
            let sender = &payload["sender"];
            return super::review::is_bot(sender, configured)
                && sender["id"].is_number()
                && self.reviews.values().any(|row| {
                    row["user"]["id"] == sender["id"]
                        && row["state"] == super::review::state(verdict)
                        && matches_commit(payload, &row["commit_id"])
                });
        }
        facts.iter().all(|event| {
            let ForgeFact::Review { review, .. } = event.forge else {
                return true;
            };
            let (Some(row), Some(observed)) = (self.reviews.get(&review), &event.review) else {
                return false;
            };
            // A signed row was checked above. A separate REST observation
            // (page zero or review detail) must match the counted row.
            observed == signed
                || (row["comments_count"] == observed["comments_count"]
                    && row["commit_id"] == observed["commit_id"]
                    && row["state"] == observed["state"]
                    && row["user"]["id"] == observed["user"]["id"])
        })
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

fn matches_commit(payload: &Value, sha: &Value) -> bool {
    [&payload["review"], payload].iter().all(|v| {
        v["commit_id"]
            .as_str()
            .is_none_or(|s| s.is_empty() || sha == s)
    })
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

// An edit can change which head a finding blocks or its priority. A
// comment ID by itself cannot distinguish two edits in the same second.
fn confirms_edit(row: &Value, edit: &Value) -> bool {
    let revision = |v: &Value| v["updated_at"].as_str().and_then(crate::fact::timestamp);
    revision(edit).is_some_and(|at| revision(row) == Some(at))
        && edit["body"].is_string()
        && row["body"] == edit["body"]
        && ["id", "login", "type", "is_bot"].iter().all(|field| {
            edit["user"]
                .get(field)
                .is_none_or(|v| v == &row["user"][field])
        })
        && [
            "path",
            "position",
            "original_position",
            "original_commit_id",
            "commit_id",
        ]
        .iter()
        .all(|field| edit.get(field).is_none_or(|v| v == &row[field]))
}

async fn read(
    repo: &ForgejoForge,
    pr: u64,
    configured: &str,
    edit: Option<&Value>,
) -> Result<Counts> {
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
        let count = review["comments_count"].as_u64().ok_or_else(incomplete)?;
        result.reviews.insert(id, review);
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
            if edit.is_some_and(|e| e["id"] == id && !confirms_edit(&row, e)) {
                return Err(incomplete());
            }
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
            current = repo
                .pr_value(&repo.repo, pr, MAX_JSON)
                .await
                .map_err(|_| upstream)?;
            if current["number"] != pr {
                return Err(upstream);
            }
            &current
        }
        _ => return Ok(()),
    };
    let head = match pull["state"].as_str() {
        Some("open") => Some(sha_at(pull, "/head/sha").ok_or(upstream)?),
        Some("closed") => None,
        _ => return Err(upstream),
    };
    if head.is_none()
        && facts.iter().all(|e| {
            !matches!(
                e.forge,
                ForgeFact::Review { .. } | ForgeFact::PullRequestSynchronized { .. }
            )
        })
    {
        return Ok(());
    }
    let edit = (matches!(kind, Delivery::Threads) && payload["action"] == "edited")
        .then_some(&payload["comment"]);
    let counts = read(repo, pr, configured, edit)
        .await
        .ok()
        .filter(|c| c.confirms(kind, payload, facts, configured));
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
        // Place the count before any fact exposing the live head. A
        // review itself carries a count, and pushes are paired separately
        // with their own counts after timeline receipt deduplication.
        let index = facts
            .iter()
            .position(|event| {
                matches!(
                    event.forge,
                    ForgeFact::PullRequestOpened
                        | ForgeFact::PullRequestEdited { .. }
                        | ForgeFact::PullRequestLabelled { .. }
                )
            })
            .unwrap_or(facts.len());
        facts.insert(
            index,
            fact.into_event(&repo.repo, Some(pr), Some(head))
                .map_err(|_| upstream)?,
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests;
