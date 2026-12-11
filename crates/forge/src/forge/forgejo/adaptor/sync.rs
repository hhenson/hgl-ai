use std::collections::BTreeSet;

use axum::http::StatusCode;
use hgl_ai_proto::events::forge::{exact_commit, timestamp};
use serde::Deserialize;
use serde_json::Value;

use super::super::{ForgejoForge, MAX_LIST};
use super::normalize::id;

const BAD: StatusCode = StatusCode::BAD_REQUEST;
const UPSTREAM: StatusCode = StatusCode::BAD_GATEWAY;

#[derive(Deserialize)]
struct Push {
    is_force_push: bool,
    commit_ids: Vec<String>,
}

pub(super) async fn observe(
    repo: &ForgejoForge<'_>,
    pr: u64,
    payload: &Value,
) -> Result<Vec<(u64, String)>, StatusCode> {
    let pull = &payload["pull_request"];
    let revision = date(&pull["updated_at"]).ok_or(BAD)?;
    let head = sha(&pull["head"]["sha"]).ok_or(BAD)?;
    let sender = actor(&payload["sender"]).ok_or(BAD)?;
    let opener = actor(&pull["user"]).ok_or(BAD)?;
    let api = repo.repo_api(&repo.resolved().repo).map_err(|_| UPSTREAM)?;
    // Forgejo writes the push row before notifying the synchronized hook.
    // Page zero asks for the full visible timeline, bounded by MAX_LIST.
    let timeline = repo
        .get(
            "adaptor PR push timeline",
            &format!("{api}/issues/{pr}/timeline?page=0"),
            MAX_LIST,
        )
        .await
        .map_err(|_| UPSTREAM)?;

    let mut ids = BTreeSet::new();
    let mut exact = Vec::new();
    let mut omitted = Vec::new();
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
        if author != sender || date(&row["created_at"]).ok_or(UPSTREAM)? != revision {
            continue;
        }
        let body = row["body"].as_str().ok_or(UPSTREAM)?;
        let push: Push = serde_json::from_str(body).map_err(|_| UPSTREAM)?;
        if push.is_force_push && push.commit_ids.len() != 2 {
            return Err(UPSTREAM);
        }
        match push.commit_ids.last() {
            // PR creation can insert a normal nonempty push row by the opener.
            // A first row with that shape cannot establish a synchronization.
            Some(_) if first && author == opener && !push.is_force_push => {}
            Some(commit) if commit == head => exact.push((row_id, commit.clone())),
            Some(commit) if exact_commit(commit) => {}
            Some(_) => return Err(UPSTREAM),
            None => omitted.push(row_id),
        }
    }

    if !omitted.is_empty() {
        let base = sha(&pull["base"]["sha"]).ok_or(BAD)?;
        let reachable = head == base
            || repo
                .count_commits(&api, head, base)
                .await
                .map_err(|_| UPSTREAM)?
                == Some(0);
        if reachable {
            // An empty fast-forward range means its head was reachable from
            // the base. Require a single compatible row before using the
            // signed head as its target. Replays keep the same timeline ID.
            let ([row_id], []) = (omitted.as_slice(), exact.as_slice()) else {
                return Err(UPSTREAM);
            };
            return Ok(vec![(*row_id, head.to_owned())]);
        }
    }

    if exact.is_empty() {
        return Err(UPSTREAM);
    }
    Ok(exact)
}

fn actor(value: &Value) -> Option<i64> {
    value["id"].as_i64().filter(|id| *id != 0)
}

fn date(value: &Value) -> Option<String> {
    timestamp(value.as_str()?)
}

fn sha(value: &Value) -> Option<&str> {
    value.as_str().filter(|commit| exact_commit(commit))
}
