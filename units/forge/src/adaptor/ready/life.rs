//! The claim of a task that was opened again. The claim is one document for all
//! lives of the task. A later life starts it anew, on any branch, once the pull
//! request of the life before is closed.
use super::{BTreeMap, BTreeSet, Cause, Hub, Intent, Life, Past, Ready, Result, Revision};
use super::{hub_away, new_id, refuse, retry, unread};
use crate::MAX_JSON;
use serde_json::json;

impl Ready<'_> {
    /// A claim that has sent nothing yet, of the first life until it adopts another.
    pub(super) fn claim(&self, past: Vec<Past>) -> Intent {
        Intent {
            repository: self.repo.full(&self.work.repo),
            issue: self.work.issue,
            branch: self.work.branch.clone(),
            base: self.base.into(),
            writer_id: self.row.writer_id,
            marker: new_id(),
            unsent: true,
            refused: BTreeSet::new(),
            reasons: BTreeMap::new(),
            created: None,
            pr: None,
            confirmed_head: None,
            empty_opening: None,
            tips: Vec::new(),
            starts: Vec::new(),
            sent: None,
            rejected: None,
            life: 0,
            begun: BTreeMap::new(),
            past,
        }
    }

    /// The claim for `life`, from the saved one of a life before, and whether it is a
    /// new one, which only the create saves. An open pull request goes on in the later
    /// life: the forge takes no second one of its branch. The caller adopts the life for
    /// that one, once the Ready has passed: a refused one must not bind it to this life.
    pub(super) async fn reopened(
        &self,
        hub: &dyn Hub,
        key: &str,
        mut intent: Intent,
        mut revision: Revision,
        life: &Life,
    ) -> Result<(Intent, Revision, bool)> {
        let last = match intent.pr {
            Some(pr) => Some((pr, self.is_open(pr).await?)),
            // The number in the create's answer is no proof: only the marker is.
            None if !intent.unsent => {
                let made = self.lost(&intent).await?;
                if made.is_none() && self.settling(hub, key, &mut intent, &mut revision).await? {
                    return Err(retry(
                        "the pull request of the task's ended life can still appear on the forge",
                    ));
                }
                made
            }
            None => None,
        };
        if let Some((pr, true)) = last {
            if intent.branch != self.work.branch {
                return Err(refuse(
                    Cause::Branch,
                    format!(
                        "pull request #{pr} of branch {} is still open from before the task was opened again: close it, then send a new Ready, or push the work there",
                        intent.branch
                    ),
                ));
            }
            return Ok((intent, revision, false));
        }
        let mut past = intent.past;
        if let Some((pr, _)) = last {
            let created = intent.created;
            let empty_opening = intent.empty_opening.filter(|_| created == Some(pr));
            past.push(Past { pr, empty_opening });
        }
        let mut claim = self.claim(past);
        (claim.life, claim.begun) = (intent.life, intent.begun);
        claim.adopt(life, &self.work.worker);
        Ok((claim, revision, true))
    }

    /// Whether a create with no known pull request can still arrive. A claim from before
    /// the time was saved counts from now.
    pub(super) async fn settling(
        &self,
        hub: &dyn Hub,
        key: &str,
        intent: &mut Intent,
        revision: &mut Revision,
    ) -> Result<bool> {
        let now = hub.clock().now();
        let sent = match intent.sent {
            Some(sent) => sent,
            None => {
                intent.sent = Some(now);
                let saved = hub.doc_update(key, json!(intent), *revision).await;
                *revision = saved.map_err(|_| hub_away())?;
                now
            }
        };
        Ok(now - sent < chrono::Duration::seconds(self.settle_s.into()))
    }

    /// Of a verified one. Not if the forge has it no more.
    async fn is_open(&self, pr: u64) -> Result<bool> {
        let unusable = || unread("the pull request of the task's ended life");
        let path = format!("{}/pulls/{pr}", self.api()?);
        let pull = self
            .repo
            .get_opt("pull request of an ended life", &path, MAX_JSON)
            .await
            .map_err(|_| unusable())?;
        let Some(pull) = pull else {
            return Ok(false);
        };
        match pull["state"].as_str() {
            Some("open") if pull["number"] == pr => Ok(true),
            Some("closed") if pull["number"] == pr => Ok(false),
            _ => Err(unusable()),
        }
    }
}
