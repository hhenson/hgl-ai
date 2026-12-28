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
    /// When it last sent the close, or was about to.
    at: Time,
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

/// One operation at a time looks at an issue, claims it and closes it.
#[derive(Default)]
pub(super) struct Closes(Turns);

/// The turn at one issue, until it is dropped. Take it before the read that says that the
/// issue is open: the close of the one before is seen then.
pub(super) struct Turn<'a> {
    hub: &'a dyn Hub,
    repo: &'a ForgejoForge,
    issue: u64,
    key: String,
    _turn: OwnedMutexGuard<()>,
}

impl Closes {
    pub(super) async fn turn<'a>(
        &self,
        hub: &'a dyn Hub,
        repo: &'a ForgejoForge,
        issue: u64,
    ) -> Turn<'a> {
        let key = format!("doc.forge.closes.{}", digest(&(&repo.repo, issue)));
        let _turn = self.0.of(&key).await;
        Turn {
            hub,
            repo,
            issue,
            key,
            _turn,
        }
    }
}

impl Turn<'_> {
    /// Claims this open issue for `by`, right before it sends the close. False: `by` has
    /// closed it before, and somebody opened it again. With `seen` `by` has looked for that
    /// itself, and nothing is read here: it is the last record from that time on, or 0.
    ///
    /// A close with no answer can still arrive for `settle_s`. Until then no other claims
    /// the issue, so that it is not taken for the other's.
    pub(super) async fn claim(
        &self,
        writer: u64,
        by: &str,
        settle_s: u32,
        seen: Option<(u64, Time)>,
    ) -> Result<bool, String> {
        let hub_away = |_| "the hub could not be read or written".to_owned();
        let Self {
            hub,
            repo,
            issue,
            key,
            ..
        } = self;
        let saved = hub.doc_get(key).await.map_err(hub_away)?;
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
                return Ok(false);
            }
        }
        let now = hub.clock().now();
        if let Some(last) = claims.last_mut().filter(|last| last.by == by) {
            last.at = now;
        } else {
            let settle = chrono::Duration::seconds(settle_s.into());
            if claims.last().is_some_and(|last| now < last.at + settle) {
                return Err(format!(
                    "another close of issue #{issue} can still arrive for up to {settle_s} s"
                ));
            }
            // Its earlier ones closed nothing, so two that keep failing do not fill the record.
            claims.retain(|claim| claim.by != by);
            let last = rows.iter().filter_map(|row| row["id"].as_u64()).max();
            let (after, since) = seen.map_or((last.unwrap_or(0), None), |(after, since)| {
                (after, (after == 0).then_some(since))
            });
            claims.push(Claim {
                by: by.to_owned(),
                at: now,
                after,
                since,
            });
        }
        match saved {
            Some(doc) => hub.doc_update(key, json!(claims), doc.revision).await,
            None => hub.doc_create(key, json!(claims)).await,
        }
        .map_err(hub_away)?;
        Ok(true)
    }
}
