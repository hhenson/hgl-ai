//! Which operation of the adaptor closed an issue. All of them close as one user, and
//! the forge's record of a close names no more than that. So each operation claims the
//! issue in the hub before it closes it. A close belongs to the claim that was the last
//! one when it was made.
use super::{ForgejoForge, ready::Turns, sync};
use crate::fact::digest;
use chrono::Duration;
use hgl_ai_kit::{Hub, HubError, Revision, Time};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::OwnedMutexGuard;

#[derive(Serialize, Deserialize)]
struct Claim {
    by: String,
    /// The close is sent, or about to be, and its end is not saved.
    sending: bool,
    /// From then on no close that was sent before can still arrive.
    free: Time,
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

/// A saved send can predate the key's latest claim if a retry stopped
/// between saving that claim and saving the send, or was refused.
#[derive(Default)]
pub(super) struct Bounds {
    claim: Option<Claim>,
    next: Option<Claim>,
}

impl Bounds {
    pub(super) fn contains(&self, row: &Value) -> bool {
        self.claim.as_ref().is_none_or(|claim| !claim.follows(row))
            && self.next.as_ref().is_none_or(|next| next.follows(row))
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
    settle: Duration,
    /// All that this turn reads is read after it.
    began: Time,
    _turn: OwnedMutexGuard<()>,
}

impl Closes {
    /// A close with no answer can still arrive for `settle_s` after its request has ended.
    pub(super) async fn turn<'a>(
        &self,
        hub: &'a dyn Hub,
        repo: &'a ForgejoForge,
        issue: u64,
        settle_s: u32,
    ) -> Turn<'a> {
        let key = format!("doc.forge.closes.{}", digest(&(&repo.repo, issue)));
        let _turn = self.0.of(&key).await;
        let turn = Turn {
            hub,
            repo,
            issue,
            key,
            settle: Duration::seconds(settle_s.into()),
            began: hub.clock().now(),
            _turn,
        };
        turn.recover().await;
        turn
    }
}

impl Turn<'_> {
    async fn claims(&self) -> Result<(Vec<Claim>, Option<Revision>), String> {
        let Some(doc) = self.hub.doc_get(&self.key).await.map_err(hub_away)? else {
            return Ok((Vec::new(), None));
        };
        let claims = serde_json::from_value(doc.value)
            .map_err(|_| format!("the record {} is not readable", self.key))?;
        Ok((claims, Some(doc.revision)))
    }

    async fn save(&self, claims: &[Claim], revision: Option<Revision>) -> Result<(), String> {
        match revision {
            Some(revision) => {
                self.hub
                    .doc_update(&self.key, json!(claims), revision)
                    .await
            }
            None => self.hub.doc_create(&self.key, json!(claims)).await,
        }
        .map_err(hub_away)?;
        Ok(())
    }

    /// The turn before is over, so its request has ended. Where that was not saved nobody
    /// knows when, and the time counts from now. If this is not saved, the next turn does it.
    async fn recover(&self) {
        let Ok((mut claims, revision)) = self.claims().await else {
            return;
        };
        if let Some(last) = claims.last_mut().filter(|last| last.sending) {
            last.sending = false;
            last.free = self.began + self.settle;
            let _ = self.save(&claims, revision).await;
        }
    }

    /// A write reads its own timeline in spans. Only rows before the next claim
    /// can confirm it. A write from before claims began precedes the first claim.
    pub(super) async fn bounds(&self, by: &str) -> Result<Bounds, String> {
        let (claims, _) = self.claims().await?;
        let index = claims.iter().position(|c| c.by == by);
        let mut claims = claims.into_iter();
        let claim = index.and_then(|i| claims.nth(i));
        Ok(Bounds {
            claim,
            next: claims.next(),
        })
    }

    /// Claims this open issue for `by`, before it sends the close. False: `by` has
    /// closed it before, and somebody opened it again. With `seen` `by` has looked for that
    /// itself, and nothing is read here: it is the last record from that time on, or 0.
    ///
    /// While a close can still arrive nobody claims the issue, nor one that looked at it
    /// before that was over. Another would take that close for its own. And `by` itself
    /// would send a second one, so that the first could close what somebody opened again.
    pub(super) async fn claim(
        &self,
        writer: u64,
        by: &str,
        seen: Option<(u64, Time)>,
    ) -> Result<bool, String> {
        let Self { repo, issue, .. } = self;
        let (mut claims, revision) = self.claims().await?;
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
        if claims
            .last()
            .is_some_and(|last| last.sending || self.began < last.free)
        {
            return Err(format!("a close of issue #{issue} can still arrive"));
        }
        if let Some(last) = claims.last_mut().filter(|last| last.by == by) {
            last.sending = true;
        } else {
            // Its earlier ones closed nothing, so two that keep failing do not fill the record.
            claims.retain(|claim| claim.by != by);
            let last = rows.iter().filter_map(|row| row["id"].as_u64()).max();
            let (after, since) = seen.map_or((last.unwrap_or(0), None), |(after, since)| {
                (after, (after == 0).then_some(since))
            });
            claims.push(Claim {
                by: by.to_owned(),
                sending: true,
                free: self.began,
                after,
                since,
            });
        }
        self.save(&claims, revision).await?;
        Ok(true)
    }

    /// The request that `by` claimed the issue for has ended. Only with `done` is it sure
    /// that nothing of it can still arrive. Where this is not saved, the next turn sees to it.
    pub(super) async fn ended(&self, by: &str, done: bool) {
        let settled = self.hub.clock().now() + self.settle;
        let Ok((mut claims, revision)) = self.claims().await else {
            return;
        };
        if let Some(last) = claims.last_mut().filter(|last| last.by == by) {
            last.sending = false;
            if !done {
                last.free = last.free.max(settled);
            }
            let _ = self.save(&claims, revision).await;
        }
    }
}

fn hub_away(_: HubError) -> String {
    "the hub could not be read or written".into()
}
