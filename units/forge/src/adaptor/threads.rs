//! Forgejo line conversations and the blocking count for each observed head.
use super::{Delivery, review};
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
    /// Every conversation, also one that blocks nothing.
    total: u64,
}

impl Counts {
    fn at(&self, head: &str) -> u64 {
        self.other + self.bot.get(head).copied().unwrap_or_default()
    }

    // Compare the signed observation and any page-zero review records
    // against the counted list. Its own totals can agree while it lags.
    fn confirms(&self, kind: Delivery, payload: &Value, evidence: &review::Evidence) -> bool {
        if !evidence.agrees(&self.reviews) {
            return false;
        }
        // Forgejo also sends inline changes as PR issue comments. Only
        // a dedicated thread hook proves membership, but a deleted ID
        // must be absent from the inline list in either case.
        let deleted = payload["action"] == "deleted";
        if matches!(kind, Delivery::Threads)
            || (deleted && matches!(kind, Delivery::Comment { pull: true }))
        {
            let Some(id) = payload["comment"]["id"].as_u64().filter(|n| *n > 0) else {
                return false;
            };
            if self.comments.contains(&id) == deleted {
                return false;
            }
        }
        let signed = &payload["review"];
        let matches_count = |row: &Value| {
            signed
                .get("comments_count")
                .is_none_or(|count| *count == row["comments_count"])
        };
        if let Some(id) = signed["id"].as_u64() {
            let Some(row) = self.reviews.get(&id) else {
                return false;
            };
            if !matches_count(row) {
                return false;
            }
            if let Delivery::Review(verdict) = kind
                && (row
                    .get("state")
                    .is_some_and(|s| *s != review::state(verdict))
                    || row["user"]
                        .get("id")
                        .is_some_and(|user| *user != payload["sender"]["id"])
                    || row
                        .get("commit_id")
                        .is_some_and(|sha| !matches_commit(payload, sha)))
            {
                return false;
            }
        } else if let Delivery::Review(verdict) = kind {
            // Without a review ID, all signed fields must agree on one
            // row. A count from a different reviewer cannot confirm it.
            let sender = &payload["sender"];
            return sender["id"].is_number()
                && self.reviews.values().any(|row| {
                    row["user"]["id"] == sender["id"]
                        && row["state"] == review::state(verdict)
                        && matches_commit(payload, &row["commit_id"])
                        && matches_count(row)
                });
        }
        true
    }

    // A matching login alone cannot exempt a human finding. Forgejo
    // normally supplies no bot flag, so those openers always block.
    fn add(&mut self, first: &Value, review_id: u64, configured: &str) -> Result<()> {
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
            // Forgejo 15 puts the line's blame commit on the comment.
            // Only use it if the opener's review omits its commit.
            let review = self.reviews.get(&review_id).ok_or_else(incomplete)?;
            let fallback = review.get("commit_id").unwrap_or(&first["commit_id"]);
            let commit = first["original_commit_id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or_else(|| fallback.as_str())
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

/// Each review with its ID and its inline comments, checked against its count.
async fn conversations(repo: &ForgejoForge, pr: u64) -> Result<Vec<(u64, Value, Vec<Value>)>> {
    let api = repo.repo_api(&repo.repo)?;
    let path = format!("{api}/pulls/{pr}/reviews");
    let mut found = Vec::new();
    let mut budget = MAX_LIST;
    let mut ids = BTreeSet::new();
    for review in review::submitted(repo, &path).await? {
        let review_id = review["id"]
            .as_u64()
            .filter(|n| *n > 0 && ids.insert(*n))
            .ok_or_else(incomplete)?;
        let count = review["comments_count"].as_u64().ok_or_else(incomplete)?;
        if count == 0 {
            found.push((review_id, review, Vec::new()));
            continue;
        }
        let url = repo.url(&format!("{path}/{review_id}/comments"));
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
        found.push((review_id, review, rows));
    }
    Ok(found)
}

/// The current inline comment `id` of the PR. `None`: no review has it.
pub(super) async fn inline_comment(repo: &ForgejoForge, pr: u64, id: u64) -> Result<Option<Value>> {
    let found = conversations(repo, pr).await?;
    let mut rows = found
        .into_iter()
        .flat_map(|(_, _, rows)| rows)
        .filter(|row| row["id"] == id);
    let row = rows.next();
    if rows.next().is_some() {
        return Err(incomplete());
    }
    Ok(row)
}

async fn read(
    repo: &ForgejoForge,
    pr: u64,
    configured: &str,
    edit: Option<&Value>,
) -> Result<Counts> {
    let mut result = Counts::default();
    let mut first = BTreeMap::new();
    for (review_id, review, rows) in conversations(repo, pr).await? {
        result.reviews.insert(review_id, review);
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
            if first.get(&key).is_none_or(|(prior, _, _)| id < *prior) {
                first.insert(key, (id, row, review_id));
            }
        }
    }
    // Only a v3 resolution record can close a conversation. Forgejo's
    // resolver and v2 dispositions provide no such evidence.
    result.total = first.len() as u64;
    for (_, opener, review_id) in first.into_values() {
        result.add(&opener, review_id, configured)?;
    }
    Ok(result)
}

/// The conversations that are not resolved, which is all of them, and the
/// reviews of the same read.
pub(super) async fn unresolved(
    repo: &ForgejoForge,
    pr: u64,
    configured: &str,
) -> Result<(u64, Vec<Value>)> {
    let counts = read(repo, pr, configured, None).await?;
    Ok((counts.total, counts.reviews.into_values().collect()))
}

pub(super) async fn observe(
    ingress: &super::Ingress,
    repo: &ForgejoForge,
    kind: Delivery,
    payload: &Value,
    evidence: &review::Evidence,
    facts: &mut Vec<Event>,
) -> std::result::Result<(), StatusCode> {
    let pr = kind.number(payload)?;
    let upstream = StatusCode::BAD_GATEWAY;
    let current;
    let pull = match kind {
        Delivery::PullRequest | Delivery::PullLabel => &payload["pull_request"],
        Delivery::Review(_) | Delivery::Threads | Delivery::Comment { pull: true } => {
            current = ingress.live_pull(ingress.hub.as_ref(), repo, pr).await?;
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
    let edit = (matches!(kind, Delivery::Threads | Delivery::Comment { pull: true })
        && payload["action"] == "edited")
        .then_some(&payload["comment"]);
    let counts = read(repo, pr, &ingress.review_bot, edit)
        .await
        .ok()
        .filter(|c| c.confirms(kind, payload, evidence));
    for event in facts.iter_mut() {
        let count = counts
            .as_ref()
            .zip(event.commit.as_deref())
            .map(|(c, h)| c.at(h));
        match &mut event.forge {
            ForgeFact::Review { blocking, .. } => *blocking = count,
            ForgeFact::PullRequestSynchronized { .. } => {
                event.push_blocking = count;
                // A Ready push is itself the live snapshot. Publication
                // pairs it with this count, with no second head to refresh.
                if event.binding.is_some() {
                    return Ok(());
                }
            }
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
