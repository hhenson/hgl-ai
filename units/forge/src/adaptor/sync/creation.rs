use axum::http::StatusCode;
use serde_json::Value;
use std::collections::BTreeMap;

use crate::{ForgejoForge, MAX_JSON, MAX_LIST, PAGE_LIMIT, http, sha_at};

use super::{Target, UPSTREAM};

struct History {
    initial: String,
    updates: Vec<Value>,
    // A later reopen need not have a push of its own. Keep the feed
    // position of each reopen keyed by both timeline comment IDs.
    reopens: BTreeMap<(u64, u64), u64>,
}

impl History {
    fn reopen_action(&self, close: u64, reopen: u64) -> Option<(u64, u64)> {
        self.reopens
            .get(&(close, reopen))
            .map(|&action| (reopen, action))
    }

    // A push queued before POST can appear just after create in the
    // activity feed. Only a 201 at the base accounts for a missing
    // opening row. Require the complete edge to that exact head.
    fn reconcile(mut self, empty_opening: Option<&str>) -> Result<Self, StatusCode> {
        if let Some(opening) = empty_opening
            && self.initial != opening
        {
            let first = self.updates.first().ok_or(UPSTREAM)?;
            let head = transition(first, &self.initial)?;
            if head != opening {
                return Err(UPSTREAM);
            }
            self.initial = head;
            self.updates.remove(0);
        }
        Ok(self)
    }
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
    empty_opening: Option<&str>,
    after_reopen: bool,
) -> Result<(), StatusCode> {
    let history = history(repo, api, pr, opener, pull)
        .await?
        .reconcile(empty_opening)?;
    let mut tip = history.initial;
    for action in &history.updates {
        tip = transition(action, &tip)?;
        if pull["head"]["sha"] == tip {
            return (action["act_user_id"].as_i64() == Some(opener))
                .then_some(())
                .ok_or(UPSTREAM);
        }
        if !after_reopen {
            break;
        }
    }
    Err(UPSTREAM)
}

// A reopen delivery can already see post-reopen updates before their
// push rows exist. Never infer the end of the closure from the feed tip.
pub(in crate::adaptor) async fn reopen_boundary(
    repo: &ForgejoForge,
    pr: u64,
    pull: &Value,
    close: u64,
) -> Result<Option<(u64, u64)>, StatusCode> {
    if !local_head(repo, pull) {
        return Ok(None);
    }
    let api = repo.repo_api(&repo.repo).map_err(|_| UPSTREAM)?;
    let timeline = super::timeline(repo, &api, pr).await?;
    let mut rows = timeline
        .as_array()
        .ok_or(UPSTREAM)?
        .iter()
        .rev()
        .filter(|row| matches!(row["type"].as_str(), Some("close" | "reopen")));
    let (Some(reopened), Some(closed)) = (rows.next(), rows.next()) else {
        return Ok(None);
    };
    if closed["type"] != "close" || closed["id"] != close || reopened["type"] != "reopen" {
        return Ok(None);
    }
    let id = reopened["id"]
        .as_u64()
        .filter(|id| *id > close)
        .ok_or(UPSTREAM)?;
    let opener = super::actor(&pull["user"]).ok_or(UPSTREAM)?;
    let feed = history(repo, &api, pr, opener, pull).await?;
    Ok(feed.reopen_action(close, id))
}

// Open periods have one row per update, including empty ranges. Only
// between periods can activity lack a row. Match entire contiguous runs,
// leaving enough edges for every later run. The final run must end at
// the live tip, including when it already contains a published push.
fn positions(
    tips: &[String],
    feed: &History,
    targets: &[Target],
    progress: &super::Progress,
) -> Result<Vec<usize>, StatusCode> {
    let updates = &feed.updates;
    let mut positions = Vec::with_capacity(targets.len());
    let mut consumed = 0;
    for run in targets.chunk_by(|_, next| next.reopen.is_none()) {
        let remaining = targets.len() - positions.len();
        let latest = updates.len().checked_sub(remaining).ok_or(UPSTREAM)?;
        // A hook or scan can publish a timeline ID before its activity
        // position is verified. Locate the earliest complete match for
        // a published run independently of the live tip. The final
        // length check then rejects activity beyond that match until
        // the missing timeline rows arrive.
        let mut first = if remaining == run.len() && run[0].id > progress.through {
            latest
        } else {
            consumed
        };
        // The activity pair can arrive after the reopen snapshot.
        // With no matching pair, retain the earliest candidate.
        if let Some((close, reopen)) = run[0].reopen
            && let Some((_, action)) = progress
                .reopen_action
                .filter(|(id, _)| *id == reopen)
                .or_else(|| feed.reopen_action(close, reopen))
        {
            let prefix = updates.partition_point(|row| row["id"].as_u64() <= Some(action));
            first = first.max(prefix);
        }
        let last = if run[0].reopen.is_some() { latest } else { 0 };
        let start = (first..=last)
            .find(|&start| {
                run.iter().enumerate().all(|(offset, row)| {
                    let edge = start + offset;
                    row.before.as_ref().is_none_or(|sha| sha == &tips[edge])
                        && row.head.as_ref().is_none_or(|sha| sha == &tips[edge + 1])
                        && progress
                            .verified_position
                            .is_none_or(|(id, count)| row.id != id || count == (edge + 1) as u64)
                })
            })
            .ok_or(UPSTREAM)?;
        consumed = start + run.len();
        positions.extend(start..consumed);
    }
    if consumed != updates.len() {
        return Err(UPSTREAM);
    }
    Ok(positions)
}

// The live ref can visit B repeatedly while the timeline still ends at
// an earlier B. Check the full chain of ref updates and match every
// PR push in order before using the final ID for a binding.
pub(super) async fn prove_current(
    repo: &ForgejoForge,
    api: &str,
    pr: u64,
    opener: i64,
    pull: &Value,
    targets: &[Target],
    progress: &super::Progress,
) -> Result<Option<u64>, StatusCode> {
    let feed = history(repo, api, pr, opener, pull)
        .await?
        .reconcile(progress.empty_opening.as_deref())?;
    let updates = &feed.updates;
    // Forgejo can include an opening snapshot as the first pull_push.
    // An empty range occupies a row but supplies no target.
    let targets = match targets {
        [opening, rest @ ..]
            if opening.reopen.is_none()
                && opening.before.is_none()
                && (opening.head.as_ref() == Some(&feed.initial)
                    || (opening.head.is_none() && rest.len() == updates.len())) =>
        {
            rest
        }
        rows => rows,
    };
    let mut tips = vec![feed.initial.clone()];
    for action in updates {
        tips.push(transition(action, tips.last().ok_or(UPSTREAM)?)?);
    }
    let tip = tips.last().ok_or(UPSTREAM)?;
    if pull["head"]["sha"] != *tip {
        return Err(UPSTREAM);
    }
    let positions = positions(&tips, &feed, targets, progress)?;
    let mut remaining = targets.iter().zip(positions).peekable();
    let mut visits = 0;
    let mut pending = progress.moves.as_slice();
    // A legacy cursor may name a later publication than the original
    // opening. Never count the opening itself as a pending ref move.
    let mut indexed = progress.indexed.clone();
    let mut first = true;
    let mut unmatched = false;
    for (edge, pair) in tips.windows(2).enumerate() {
        let &(target, position) = remaining.peek().ok_or(UPSTREAM)?;
        let matched = edge == position;
        if matched {
            remaining.next();
        } else if target.id > progress.through {
            unmatched = true;
        }
        // Only the first transition beyond the saved position can
        // explain a revision at the preceding head without a return.
        // An earlier title row cannot identify a snapshot in the
        // same second. Keep that push ineligible until a distinct,
        // later target passes the visit checks below.
        if first && target.id > progress.through {
            first = false;
            if matched
                && let Some(&at) = progress.revisions.get(&pair[0])
                && (at < target.created
                    || (at == target.created
                        && target.title_change == Some(at)
                        && targets
                            .last()
                            .is_some_and(|last| last.created > at && last.head != target.head)))
            {
                indexed.remove(&pair[0]);
            }
        }
        // The ref transition supplies the target even if the timeline
        // range was empty. It still counts as a visit in the gap.
        if target.id > progress.through {
            indexed.remove(&pair[1]);
            if tip == &pair[1] {
                visits += 1;
            }
            if let Some((next, rest)) = pending.split_first()
                && next == &pair[1]
            {
                pending = rest;
            }
        }
    }
    if !indexed.is_empty()
        || !pending.is_empty()
        || (unmatched && visits > 1)
        || !progress.identifies_visit(tip, visits)
    {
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
    empty_opening: Option<&str>,
) -> Result<(u64, u64, Option<String>), StatusCode> {
    let api = repo.repo_api(&repo.repo).map_err(|_| UPSTREAM)?;
    let opener = super::actor(&pull["user"]).ok_or(UPSTREAM)?;
    let History {
        initial, updates, ..
    } = history(repo, &api, pr, opener, pull)
        .await?
        .reconcile(empty_opening)?;
    let mut tip = initial;
    let mut position = 0;
    let mut first = None;
    for (index, action) in updates.iter().enumerate() {
        tip = transition(action, &tip)?;
        // Claim replay may later prove this edge was the opening.
        if index == 0 && empty_opening.is_none() {
            first = Some(tip.clone());
        }
        if pull["head"]["sha"] == tip {
            position = index as u64 + 1;
        }
    }
    Ok((position, updates.len() as u64, first))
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

fn local_head(repo: &ForgejoForge, pull: &Value) -> bool {
    pull["head"]["repo"]["full_name"]
        .as_str()
        .is_some_and(|name| name.eq_ignore_ascii_case(&repo.full(&repo.repo)))
}

async fn history(
    repo: &ForgejoForge,
    api: &str,
    pr: u64,
    opener: i64,
    pull: &Value,
) -> Result<History, StatusCode> {
    // The base repo token only reads the configured repository's own feed.
    if !local_head(repo, pull) {
        return Err(UPSTREAM);
    }
    let branch = pull["head"]["ref"].as_str().ok_or(UPSTREAM)?;
    let reference = format!("refs/heads/{branch}");
    let number = pr.to_string();
    // Read the newest-first feed through the last ref activity before
    // creation. Reject shifted pages instead of counting a move twice.
    let mut updates = Vec::new();
    let mut reopens = BTreeMap::new();
    let mut pending_reopen = None;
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
            let this_pr = || {
                row["content"].as_str().is_some_and(|text| {
                    serde_json::from_str::<Vec<String>>(text)
                        .ok()
                        .is_some_and(|fields| fields.first() == Some(&number))
                })
            };
            // Newest first, so a reopen precedes its close. Pair only
            // adjacent status actions for this PR, even across pages.
            if !opened && row["op_type"] == "reopen_pull_request" && this_pr() {
                pending_reopen = row["comment_id"].as_u64().map(|comment| (comment, id));
            } else if !opened && row["op_type"] == "close_pull_request" && this_pr() {
                if let (Some((reopen, action)), Some(close)) =
                    (pending_reopen.take(), row["comment_id"].as_u64())
                    && close > 0
                    && close < reopen
                    && reopens.insert((close, reopen), action).is_some()
                {
                    return Err(UPSTREAM);
                }
            } else if row["op_type"] == "create_pull_request"
                && row["act_user_id"].as_i64() == Some(opener)
                && this_pr()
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
                    return Ok(History {
                        initial,
                        updates,
                        reopens,
                    });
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

#[cfg(test)]
mod tests {
    use super::super::{Progress, current_position, observe};
    use super::*;
    use crate::{http::scripted::Scripted, provider};
    use serde_json::json;
    use std::sync::Arc;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const C: &str = "cccccccccccccccccccccccccccccccccccccccc";
    const AT: &str = "2026-12-18T17:00:01Z";

    fn action(id: u64, before: &str, after: &str) -> Value {
        json!({"id":id,"op_type":"commit_repo","act_user_id":7,"ref_name":"refs/heads/work",
            "content":json!({"HeadCommit":{"Sha1":after},
                "CompareURL":format!("Owner/alpha/compare/{before}...{after}")}).to_string()})
    }

    fn push(id: u64, head: &str) -> Value {
        json!({"type":"pull_push","id":id,"user":{"id":7},"created_at":AT,
            "body":json!({"is_force_push":false,"commit_ids":[head]}).to_string()})
    }

    fn restart(
        saved: Value,
        head: &str,
        timeline: Value,
        mut feed: Vec<Value>,
    ) -> (ForgejoForge, Value, Progress) {
        feed.push(
            json!({"id":12,"op_type":"create_pull_request","act_user_id":7,
            "content":"[\"7\",\"Task\"]"}),
        );
        feed.push(action(11, C, A));
        let mut script = Scripted::new("https://forge.example.test/api/v1");
        for _ in 0..2 {
            script = script
                .ok(
                    "repos/Owner/alpha/issues/7/timeline?page=0",
                    &timeline.to_string(),
                )
                .page(
                    "repos/Owner/alpha/activities/feeds?page=1&limit=50",
                    &json!(feed).to_string(),
                    feed.len(),
                    None,
                );
        }
        let pull = json!({"user":{"id":7},"updated_at":AT,"head":{"sha":head,"ref":"work",
            "repo":{"full_name":"Owner/alpha"}}});
        (
            provider(Arc::new(script)),
            pull,
            serde_json::from_value(saved).unwrap(),
        )
    }

    #[tokio::test(start_paused = true)]
    async fn restored_empty_opening_keeps_the_openers_first_sync_and_ready_on_the_same_row() {
        let (repo, pull, seen) = restart(
            json!({"through":0,"moves":[],"empty_opening":B}),
            C,
            json!([push(82, C)]),
            vec![action(14, B, C), action(13, A, B)],
        );
        let hook = json!({"sender":{"id":7},"pull_request":pull});
        let rows = observe(&repo, 7, &hook, seen.empty_opening.as_deref())
            .await
            .unwrap();
        assert_eq!(rows, [(82, C.to_owned())]);
        assert_eq!(
            current_position(&repo, 7, &pull, &seen, true, None).await,
            Ok((Some(82), 1))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_missing_row_requires_both_the_saved_opening_and_a_matching_first_action() {
        for (opening, first) in [
            (None, action(13, A, B)),
            (Some(B), action(13, C, B)),
            (Some(B), action(13, A, C)),
        ] {
            let (repo, pull, seen) = restart(
                json!({"through":0,"moves":[],"empty_opening":opening}),
                C,
                json!([push(82, C)]),
                vec![action(14, B, C), first],
            );
            assert_eq!(
                current_position(&repo, 7, &pull, &seen, true, None).await,
                Err(UPSTREAM)
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn restored_tied_revision_blocks_both_ready_and_the_delayed_signed_push() {
        let (repo, pull, seen) = restart(
            json!({"through":81,"moves":[],"indexed":[A],"revisions":{(A):AT}}),
            B,
            json!([push(81,A),{"id":82,"type":"change_title","created_at":AT},push(83,B)]),
            vec![action(13, A, B)],
        );
        assert_eq!(
            current_position(&repo, 7, &pull, &seen, true, None).await,
            Err(UPSTREAM)
        );
        assert_eq!(
            current_position(&repo, 7, &pull, &seen, true, Some(83)).await,
            Ok((None, 0))
        );
    }
}
