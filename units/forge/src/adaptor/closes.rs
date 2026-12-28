//! Which operation of the adaptor closed an issue. All of them close as one user, and
//! the forge's record of a close names no more than that. So each operation claims the
//! issue in the hub before it closes it. A close belongs to the claim that was the last
//! one when it was made.
use super::{ForgejoForge, ready::Turns, sync};
use crate::fact::digest;
use hgl_ai_kit::{Hub, Time};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::OwnedMutexGuard;

#[derive(Serialize, Deserialize)]
struct Claim {
    by: String,
    /// The last record in the issue's timeline before it.
    after: u64,
    /// Where only the recent records were read and there was none: from when on they were.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    since: Option<Time>,
}

impl Claim {
    /// Whether this record of the timeline was there before the claim.
    fn follows(&self, row: &Value) -> bool {
        match self.since {
            Some(since) => sync::date(&row["created_at"]).is_some_and(|at| at < since),
            None => row["id"].as_u64().is_some_and(|id| id <= self.after),
        }
    }
}

/// One operation at a time claims an issue and closes it.
#[derive(Default)]
pub(super) struct Closes(Turns);

impl Closes {
    /// Claims this open issue for `by`: hold what it gives until the close is sent.
    /// None: `by` has closed it before, and somebody opened it again. With `seen`
    /// `by` has looked for that itself, and nothing is read here: it is the last record from
    /// that time on, or 0.
    pub(super) async fn claim(
        &self,
        hub: &dyn Hub,
        repo: &ForgejoForge,
        writer: u64,
        issue: u64,
        by: &str,
        seen: Option<(u64, Time)>,
    ) -> Result<Option<OwnedMutexGuard<()>>, String> {
        let hub_away = |_| "the hub could not be read or written".to_owned();
        let key = format!("doc.forge.closes.{}", digest(&(&repo.repo, issue)));
        let turn = self.0.of(&key).await;
        let saved = hub.doc_get(&key).await.map_err(hub_away)?;
        let mut claims: Vec<Claim> = match &saved {
            Some(doc) => serde_json::from_value(doc.value.clone())
                .map_err(|_| format!("the record {key} is not readable"))?,
            None => Vec::new(),
        };
        let rows = if seen.is_some() {
            Vec::new()
        } else {
            let api = repo.repo_api(&repo.repo).map_err(|e| e.to_string())?;
            let rows = repo.timeline(&format!("{api}/issues/{issue}")).await;
            rows.map_err(|_| format!("the timeline of issue #{issue} could not be read"))?
        };
        for (n, claim) in claims.iter().enumerate().filter(|(_, c)| c.by == by) {
            let next = claims.get(n + 1);
            if rows.iter().any(|row| {
                row["type"] == "close"
                    && row["user"]["id"] == writer
                    && !claim.follows(row)
                    && next.is_none_or(|next| next.follows(row))
            }) {
                return Ok(None);
            }
        }
        if claims.last().is_some_and(|last| last.by == by) {
            return Ok(Some(turn));
        }
        // Its earlier ones closed nothing, so two that keep failing do not fill the record.
        claims.retain(|claim| claim.by != by);
        let last = rows.iter().filter_map(|row| row["id"].as_u64()).max();
        let (after, since) = seen.map_or((last.unwrap_or(0), None), |(after, since)| {
            (after, (after == 0).then_some(since))
        });
        claims.push(Claim {
            by: by.to_owned(),
            after,
            since,
        });
        match saved {
            Some(doc) => hub.doc_update(&key, json!(claims), doc.revision).await,
            None => hub.doc_create(&key, json!(claims)).await,
        }
        .map_err(hub_away)?;
        Ok(Some(turn))
    }
}
