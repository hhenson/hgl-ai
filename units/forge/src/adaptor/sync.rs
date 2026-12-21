use std::collections::BTreeSet;

use crate::fact::exact_commit;
use axum::http::StatusCode;
use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::super::{ForgejoForge, MAX_JSON, MAX_LIST};
use super::normalize::id;

mod creation;
pub(super) use creation::activity_position;

const BAD: StatusCode = StatusCode::BAD_REQUEST;
const UPSTREAM: StatusCode = StatusCode::BAD_GATEWAY;

#[derive(Deserialize)]
struct Push {
    is_force_push: bool,
    commit_ids: Vec<String>,
}

// Page zero asks for the full visible timeline, bounded by MAX_LIST.
async fn timeline(repo: &ForgejoForge, api: &str, pr: u64) -> Result<Value, StatusCode> {
    repo.get(
        "adaptor PR timeline",
        &format!("{api}/issues/{pr}/timeline?page=0"),
        MAX_LIST,
    )
    .await
    .map_err(|_| UPSTREAM)
}

/// A branch tip can move after closure and several status changes can
/// share a second. The latest status row identifies the current closure.
pub(super) async fn close_id(
    repo: &ForgejoForge,
    pr: u64,
    pull: &Value,
) -> Result<u64, StatusCode> {
    let api = repo.repo_api(&repo.repo).map_err(|_| UPSTREAM)?;
    let rows = timeline(repo, &api, pr).await?;
    let closed = date(&pull["closed_at"]).ok_or(UPSTREAM)?;
    let mut latest = None;
    let mut ids = BTreeSet::new();
    let mut same_second_reopen = false;
    for row in rows.as_array().ok_or(UPSTREAM)? {
        if !matches!(
            row["type"].as_str(),
            Some("close" | "reopen" | "merge_pull")
        ) {
            continue;
        }
        let row_id = id(&row["id"]).map_err(|_| UPSTREAM)?;
        if !ids.insert(row_id) {
            return Err(UPSTREAM);
        }
        if row["type"] == "reopen" && date(&row["created_at"]).ok_or(UPSTREAM)? >= closed {
            same_second_reopen = true;
        }
        if latest.is_none_or(|(last, _)| row_id > last) {
            latest = Some((row_id, row));
        }
    }
    let (id, row) = latest.ok_or(UPSTREAM)?;
    // Forgejo sets closed_at before inserting the timeline row. The
    // insert can cross a second boundary, but an older row cannot prove it.
    let created = date(&row["created_at"]).ok_or(UPSTREAM)?;
    if row["type"] != "close" || created < closed {
        // The PR and timeline reads disagree. Never guess an identity.
        return Err(UPSTREAM);
    }
    // A reclose may have occurred *between* reading the PR and reading
    // the timeline. Check the lifecycle only. The REST branch tip can
    // advance even while the pull ref and closure are unchanged.
    if same_second_reopen || created > closed {
        let current = repo
            .pr_value(&repo.repo, pr, MAX_JSON)
            .await
            .map_err(|_| UPSTREAM)?;
        if current["number"] != pr
            || current["state"] != "closed"
            || current["merged"] == true
            || date(&current["closed_at"]) != Some(closed)
        {
            return Err(UPSTREAM);
        }
    }
    Ok(id)
}

pub(super) async fn observe(
    repo: &ForgejoForge,
    pr: u64,
    payload: &Value,
) -> Result<Vec<(u64, String)>, StatusCode> {
    let sender = actor(&payload["sender"]).ok_or(BAD)?;
    pushes(
        repo,
        pr,
        &payload["pull_request"],
        Source::Hook(sender),
        &Progress::default(),
    )
    .await
    .map(|rows| rows.exact)
}

// A snapshot can expose a head before the push webhook or even its
// timeline row. Require each such move in order before accepting the
// next Ready transition. The initial opening does not require a row.
#[derive(Default, Deserialize, Serialize)]
pub(super) struct Progress {
    pub through: u64,
    pub moves: Vec<String>,
    /// Lower bound on post-opening ref updates at the published head.
    #[serde(default)]
    pub updates: u64,
    /// Feed length at the last live read, possibly ahead of that head.
    #[serde(default)]
    pub activity_length: u64,
    /// A live read has no signed push identity. If another observed move
    /// overtakes it before either history advances, their eventual common
    /// prefix cannot identify the visit. Wait for a signed synchronization.
    #[serde(default)]
    pub live: bool,
    #[serde(default)]
    pub needs_sync: bool,
    /// Head immediately before the first pending move, including an
    /// opening with no pull_push. It is not itself a missing move.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap_start: Option<String>,
    /// Two distinct timeline tips read during a gap, oldest first.
    /// Neither position advances the publication cursor.
    #[serde(default)]
    pub tips: [u64; 2],
}

impl Progress {
    // Record the whole timeline's tip independently of delivery order,
    // including on a deferred Ready or a failed activity read. Replaying
    // hooks against one unchanged history yields only one observation.
    pub(super) async fn observe_tip(
        &mut self,
        repo: &ForgejoForge,
        pr: u64,
    ) -> Result<bool, StatusCode> {
        if !self.needs_sync {
            return Ok(false);
        }
        let api = repo.repo_api(&repo.repo).map_err(|_| UPSTREAM)?;
        let rows = timeline(repo, &api, pr).await?;
        let mut tip = 0;
        for row in rows.as_array().ok_or(UPSTREAM)? {
            if row["type"] == "pull_push" {
                let next = id(&row["id"]).map_err(|_| UPSTREAM)?;
                if next <= tip {
                    return Err(UPSTREAM);
                }
                tip = next;
            }
        }
        if tip <= self.tips[1].max(self.through) {
            return Ok(false);
        }
        self.tips = [self.tips[1], tip];
        Ok(true)
    }

    // On a return within a gap, the live SHA can also be the target of
    // a delayed hook for the earlier visit. Identify the intervening head
    // whether or not a live scan already recorded the return.
    fn intervening_head(&self, head: &str, moved: bool) -> Option<&str> {
        let earlier = match self.moves.split_last() {
            Some((last, earlier)) if !moved && last == head => earlier,
            _ => &self.moves,
        };
        if self.gap_start.as_deref() == Some(head) || earlier.iter().any(|h| h == head) {
            earlier.last().map(String::as_str)
        } else {
            None
        }
    }
}

enum Source {
    Hook(i64),
    Snapshot,
    Current { moved: bool, signed: Option<u64> },
}

#[derive(Default)]
struct PushRows {
    exact: Vec<(u64, String)>,
    updates: u64,
}

// A snapshot can retire older deliveries without asserting which visit
// it saw. A partial timeline ending at the live SHA gives a lower bound.
pub(super) async fn visible_push(
    repo: &ForgejoForge,
    pr: u64,
    pull: &Value,
    progress: &Progress,
) -> Option<u64> {
    pushes(repo, pr, pull, Source::Snapshot, progress)
        .await
        .ok()?
        .exact
        .pop()
        .map(|(id, _)| id)
}

// Ready and the hook resolving a gap need the same ordering evidence.
// A move requires an unused push and a strictly newer branch position.
pub(super) async fn current_position(
    repo: &ForgejoForge,
    pr: u64,
    pull: &Value,
    progress: &Progress,
    moved: bool,
    signed: Option<u64>,
) -> Result<(Option<u64>, u64), StatusCode> {
    if progress.needs_sync && signed.is_none() {
        return Err(UPSTREAM);
    }
    let mut rows = pushes(repo, pr, pull, Source::Current { moved, signed }, progress).await?;
    Ok((rows.exact.pop().map(|(id, _)| id), rows.updates))
}

async fn pushes(
    repo: &ForgejoForge,
    pr: u64,
    pull: &Value,
    source: Source,
    progress: &Progress,
) -> Result<PushRows, StatusCode> {
    let revision = date(&pull["updated_at"]).ok_or(BAD)?;
    let head = sha(&pull["head"]["sha"]).ok_or(BAD)?;
    let opener = actor(&pull["user"]).ok_or(BAD)?;
    let api = repo.repo_api(&repo.repo).map_err(|_| UPSTREAM)?;
    // Forgejo writes the push row before notifying the synchronized hook.
    let timeline = timeline(repo, &api, pr).await?;

    let mut ids = BTreeSet::new();
    let mut exact = Vec::new();
    let mut targets = Vec::new();
    let mut first_by_opener = None;
    let mut latest = None;
    let mut latest_exact = None;
    let mut latest_omitted = None;
    let mut pending = progress.moves.as_slice();
    let mut matched_through = progress.through;
    let intervening = match source {
        Source::Current {
            moved,
            signed: Some(_),
        } => progress.intervening_head(head, moved),
        _ => None,
    };
    let mut last_intervening = None;
    for row in timeline.as_array().ok_or(UPSTREAM)? {
        if row["type"] != "pull_push" {
            continue;
        }
        let row_id = id(&row["id"]).map_err(|_| UPSTREAM)?;
        let first = ids.is_empty();
        if !ids.insert(row_id) {
            return Err(UPSTREAM);
        }
        let author = actor(&row["user"]).ok_or(UPSTREAM)?;
        let created = date(&row["created_at"]).ok_or(UPSTREAM)?;
        // Forgejo inserts the comment and updates the issue in separate
        // writes. The signed revision bounds the read. The record itself
        // supplies the durable identity and exact target.
        if let Source::Hook(sender) = source {
            if author != sender || created > revision {
                continue;
            }
        } else if created > revision || ids.last() != Some(&row_id) {
            // Ready needs the latest push. Retry on a newer timeline
            // than the live read or an out-of-order push history.
            return Err(UPSTREAM);
        }
        let body = row["body"].as_str().ok_or(UPSTREAM)?;
        let push: Push = serde_json::from_str(body).map_err(|_| UPSTREAM)?;
        if push.is_force_push && push.commit_ids.len() != 2 {
            return Err(UPSTREAM);
        }
        if matches!(source, Source::Current { .. }) {
            if row_id > progress.through
                && intervening.is_some_and(|h| push.commit_ids.last().is_some_and(|tip| tip == h))
            {
                last_intervening = Some(row_id);
            }
            targets.push(push.commit_ids.last().cloned());
        }
        if row_id > progress.through
            && let Some((next, rest)) = pending.split_first()
            && push.commit_ids.last() == Some(next)
        {
            pending = rest;
            matched_through = row_id;
        }
        latest = Some((
            row_id,
            push.commit_ids.last().is_some_and(|commit| commit == head),
        ));
        match push.commit_ids.last() {
            Some(commit) if commit == head => {
                latest_exact = latest_exact.max(Some(created));
                if matches!(source, Source::Hook(_))
                    && first
                    && author == opener
                    && !push.is_force_push
                {
                    first_by_opener = Some(row_id);
                } else {
                    exact.push((row_id, commit.clone()));
                }
            }
            Some(commit) if exact_commit(commit) => {}
            Some(_) => return Err(UPSTREAM),
            None => latest_omitted = latest_omitted.max(Some(created)),
        }
    }

    if let Source::Current { moved, signed } = source {
        // The timeline may have regressed since webhook normalization.
        // Retry without spending the signed push if it disappeared.
        if let Some(push) = signed
            && !exact.iter().any(|(id, _)| *id == push)
        {
            return Err(UPSTREAM);
        }
        let updates = creation::prove_current(repo, &api, pr, opener, pull, &targets).await?;
        if !pending.is_empty()
            || updates < progress.updates
            || (moved && updates == progress.updates)
        {
            if signed.is_some() {
                // A consistent older prefix cannot resolve the gap.
                return Ok(PushRows::default());
            }
            return Err(UPSTREAM);
        }
        match latest {
            None if updates == 0 && progress.through == 0 => {}
            Some((id, true)) if id > progress.through || (!moved && id == progress.through) => {}
            _ => return Err(UPSTREAM),
        }
        if signed.is_some() && latest.map(|(id, _)| id) != Some(progress.tips[1]) {
            // A different history was read while processing this hook.
            return Err(UPSTREAM);
        }
        if intervening.is_some() {
            // A single prefix can explain all the observed changes and
            // still end at an older visit. Require a separately read
            // prefix covering that candidate, then a reversal and a
            // newer signed push. Two delayed hooks cannot prove this
            // merely by arriving together at the current live head.
            let prior = exact.iter().rev().nth(1).map(|(id, _)| *id);
            if !prior.is_some_and(|id| {
                id > progress.through
                    && id >= matched_through
                    && id <= progress.tips[0]
                    && ids.contains(&progress.tips[0])
                    && last_intervening.is_some_and(|between| between > id)
            }) {
                return Ok(PushRows::default());
            }
        }
        return Ok(PushRows { exact, updates });
    }
    let Some((last, true)) = latest else {
        return Err(UPSTREAM);
    };
    if last <= progress.through || !pending.is_empty() {
        return Err(UPSTREAM);
    }
    // An empty range carries no target. A signed hook uses a live branch
    // lookup and could refer to another push in the same second.
    if matches!(source, Source::Hook(_)) && latest_omitted >= latest_exact {
        return Err(UPSTREAM);
    }
    if first_by_opener == Some(last) {
        // Opening snapshots and genuine first pushes have the same timeline
        // shape. Corroborate a real ref update using the repository feed.
        creation::prove_first_push(repo, &api, pr, opener, pull, head).await?;
        exact.push((last, head.to_owned()));
    }
    Ok(PushRows { exact, updates: 0 })
}

fn actor(value: &Value) -> Option<i64> {
    value["id"].as_i64().filter(|id| *id != 0)
}

fn date(value: &Value) -> Option<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(value.as_str()?).ok()
}

fn sha(value: &Value) -> Option<&str> {
    value.as_str().filter(|commit| exact_commit(commit))
}
