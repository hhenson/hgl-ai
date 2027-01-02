//! The claim of a task that was opened again. The claim is one document for all
//! lives of the task. A later life starts it anew, on any branch, once the pull
//! request of the life before is closed.
use super::{BTreeMap, BTreeSet, Cause, Hub, Intent, Life, Past, Ready, Result, Revision, Time};
use super::{hub_away, new_id, refuse, retry, unread};
use crate::MAX_JSON;
use serde_json::{Value, json};

/// A marker can first turn up in any read, including preflight. Save its
/// number on the original claim before another read can contradict it.
pub(super) struct Recovery<'a> {
    pub(super) intent: Intent,
    hub: &'a dyn Hub,
    key: &'a str,
    revision: Revision,
}

impl Recovery<'_> {
    /// Its number and, only for a matching marker, whether it is open.
    pub(super) async fn observe(&mut self, pull: &Value) -> Result<(u64, Option<bool>)> {
        let number = pull["number"]
            .as_u64()
            .filter(|&n| n > 0)
            .ok_or_else(|| unread("the ended life's pull request"))?;
        if !self.intent.matches_identity(number, pull) {
            return Ok((number, None));
        }
        self.remember(number).await?;
        let open = match pull["state"].as_str() {
            Some("open") => true,
            Some("closed") => false,
            _ => return Err(unread("the ended life's pull request")),
        };
        Ok((number, Some(open)))
    }

    async fn remember(&mut self, pr: u64) -> Result<()> {
        if let Some(known) = self.intent.recovered {
            if known != pr {
                return Err(retry("the ended life's marker names two pull requests"));
            }
            return Ok(());
        }
        self.intent.recovered = Some(pr);
        self.revision = self
            .intent
            .settle(self.hub, self.key, self.revision)
            .await?;
        Ok(())
    }
}

impl<'a> Ready<'a> {
    /// A claim that has sent nothing yet, of the first life until it adopts another.
    pub(super) fn claim(&self, past: Vec<Past>) -> Intent {
        Intent {
            repository: self.repo.full(&self.work.repo),
            issue: self.work.issue,
            branch: self.work.branch.clone(),
            base: self.base.into(),
            writer_id: self.row.writer_id,
            marker: new_id(),
            closing_edit: None,
            numbers: Default::default(),
            unsent: true,
            refused: BTreeSet::new(),
            reasons: BTreeMap::new(),
            created: None,
            recovered: None,
            pr: None,
            confirmed_head: None,
            empty_opening: None,
            tips: Vec::new(),
            told: None,
            starts: Vec::new(),
            sent: None,
            dispatched_at: None,
            rejected: None,
            life: 0,
            begun: BTreeMap::new(),
            since: BTreeMap::new(),
            passing: None,
            past,
        }
    }

    /// The claim for `life`, from the saved one of a life before, and whether it is a
    /// new one, which only the create saves. An open pull request goes on in the later
    /// life: the forge takes no second one of its branch. The caller adopts the life for
    /// that one, once the Ready is published: no other may bind it to this life.
    pub(super) async fn reopened(
        &mut self,
        hub: &'a dyn Hub,
        key: &'a str,
        intent: Intent,
        revision: Revision,
        life: &Life,
    ) -> Result<(Intent, Revision, bool)> {
        let mut recovery = Recovery {
            intent,
            hub,
            key,
            revision,
        };
        let last = match recovery.intent.pr {
            Some(pr) => Some((pr, self.is_open(pr).await?)),
            None if !recovery.intent.unsent => {
                let read_at = hub.clock().now();
                let made = match self.reported(&recovery.intent).await? {
                    Some((pr, open)) => {
                        recovery.remember(pr).await?;
                        Some((pr, open))
                    }
                    None => self.recover_creation(&mut recovery).await?,
                };
                if made.is_none()
                    && self
                        .settling(
                            hub,
                            key,
                            &mut recovery.intent,
                            &mut recovery.revision,
                            read_at,
                        )
                        .await?
                {
                    return Err(retry(
                        "the pull request of the task's ended life can still appear on the forge",
                    ));
                }
                made
            }
            None => None,
        };
        let revision = recovery.revision;
        let intent = &mut recovery.intent;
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
            // What the create's answer said is of the number that it gave.
            if intent.pr.is_none() && intent.created != Some(pr) {
                intent.created = Some(pr);
                intent.confirmed_head = None;
                intent.empty_opening = None;
                intent.forget_told();
            }
            return Ok((recovery.intent, revision, false));
        }
        let mut past = intent.past.clone();
        if let Some((pr, _)) = last {
            let created = intent.created;
            let empty_opening = intent.empty_opening.clone().filter(|_| created == Some(pr));
            past.push(Past { pr, empty_opening });
        }
        let mut claim = self.claim(past);
        claim.life = intent.life;
        claim.begun = intent.begun.clone();
        claim.since = intent.since.clone();
        if !intent.unsent && intent.pr.is_none() {
            self.previous = Some(Box::new(recovery));
        }
        claim.adopt(life, &self.work.worker);
        Ok((claim, revision, true))
    }

    /// Whether a create with no known pull request can still arrive, measured at `read_at`
    /// (the start of the absence read). A claim without a persisted dispatch time (including
    /// an unresolved claim written before `dispatched_at` existed, or a stop before the
    /// dispatch time was persisted) counts from recovery.
    pub(super) async fn settling(
        &self,
        hub: &dyn Hub,
        key: &str,
        intent: &mut Intent,
        revision: &mut Revision,
        read_at: Time,
    ) -> Result<bool> {
        let dispatched_at = match intent.dispatched_at {
            Some(at) => at,
            None => {
                let now = hub.clock().now();
                intent.dispatched_at = Some(now);
                let saved = hub.doc_update(key, json!(intent), *revision).await;
                *revision = saved.map_err(|_| hub_away())?;
                now
            }
        };
        Ok(read_at < dispatched_at + chrono::Duration::seconds(self.settle_s.into()))
    }

    /// A reported number can be unrelated. Once proved, missing or conflicting
    /// evidence for that number cannot establish absence, even after settlement.
    async fn reported(&self, intent: &Intent) -> Result<Option<(u64, bool)>> {
        let Some(pr) = intent.recovered.or(intent.created) else {
            return Ok(None);
        };
        let pull = self.ended_pull(pr).await?;
        let own = pull.filter(|(pull, _)| intent.matches_identity(pr, pull));
        if own.is_none() && intent.recovered.is_some() {
            return Err(retry(
                "the forge has yet to confirm the recovered pull request",
            ));
        }
        Ok(own.map(|(_, open)| (pr, open)))
    }

    /// Of a verified one. Not if the forge has it no more.
    async fn is_open(&self, pr: u64) -> Result<bool> {
        let pull = self.ended_pull(pr).await?;
        Ok(pull.is_some_and(|(_, open)| open))
    }

    /// It, and whether it is open. None: the forge has none of this number.
    async fn ended_pull(&self, pr: u64) -> Result<Option<(Value, bool)>> {
        let unusable = || unread("the pull request of the task's ended life");
        let path = format!("{}/pulls/{pr}", self.api()?);
        let pull = self
            .repo
            .get_opt("pull request of an ended life", &path, MAX_JSON)
            .await
            .map_err(|_| unusable())?;
        let Some(pull) = pull else {
            return Ok(None);
        };
        let open = match pull["state"].as_str() {
            Some("open") if pull["number"] == pr => true,
            Some("closed") if pull["number"] == pr => false,
            _ => return Err(unusable()),
        };
        Ok(Some((pull, open)))
    }
}
