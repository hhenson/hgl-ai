//! The claim of a task that was opened again. The claim is one document for all
//! lives of the task. A later life starts it anew, on any branch, once the pull
//! request of the life before is closed.
use super::{BTreeMap, BTreeSet, Cause, Hub, Intent, Ready, Result, Revision, hub_away, new_id};
use super::{refuse, retry, unread};
use crate::MAX_JSON;
use serde_json::json;

impl Ready<'_> {
    /// A claim of this life that has sent nothing yet.
    pub(super) fn claim(&self, life: u64, past: Vec<u64>) -> Intent {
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
            life,
            past,
        }
    }

    /// The claim for `life`, from the saved one of a life before, and whether it is a
    /// new one, which only the create saves. An open pull request goes on in the later
    /// life: the forge takes no second one of its branch.
    pub(super) async fn reopened(
        &self,
        hub: &dyn Hub,
        key: &str,
        mut intent: Intent,
        revision: Revision,
        life: u64,
    ) -> Result<(Intent, Revision, bool)> {
        let last = match intent.pr.or(intent.created) {
            Some(pr) => Some((pr, self.is_open(pr).await?)),
            None if intent.is_lost() => {
                let lost = self.lost(&intent).await?;
                let settle = chrono::Duration::seconds(self.settle_s.into());
                let now = hub.clock().now();
                if lost.is_none() && intent.sent.is_some_and(|sent| now - sent < settle) {
                    return Err(retry(
                        "the pull request of the task's ended life can still appear on the forge",
                    ));
                }
                lost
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
            intent.life = life;
            let saved = hub.doc_update(key, json!(intent), revision).await;
            return Ok((intent, saved.map_err(|_| hub_away())?, false));
        }
        let mut past = intent.past;
        past.extend(last.map(|(pr, _)| pr));
        Ok((self.claim(life, past), revision, true))
    }

    /// Not if the forge has it no more.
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
