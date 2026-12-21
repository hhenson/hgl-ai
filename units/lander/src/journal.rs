//! The service record, private to the lander. One outstanding dispatch per repo.
//! CAS protects this record. Repository ownership and the Git mark are separate.
use crate::{
    evidence::Checked,
    landing::{Remotes, Staged},
    queue::LandAsk,
    review_judge::{Judgement, Outcome, judge},
    review_policy::{MAX_STAGES, PolicyDoc, check_id},
};
use anyhow::{Result, ensure};
use hgl_ai_kit::{
    Hub,
    hub::{self, Revision},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub ask: LandAsk,
    pub staged: Staged,
    pub mark: String,
    pub review: Judgement,
    state: State,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Dispatched,
    Landed,
    Missed,
    Finished,
}

fn key(repo: &str) -> Result<String> {
    ensure!(hub::is_repo(repo), "invalid repository");
    Ok(format!(
        "doc.lander.journal.{}",
        hub::key_token(repo).map_err(anyhow::Error::msg)?
    ))
}

impl Record {
    /// Check the persisted evidence without rerunning a newer policy.
    fn valid_success(&self) -> bool {
        let Outcome::Holds { rule, path, stages } = &self.review.outcome else {
            return false;
        };
        let mut names = BTreeSet::new();
        let mut receipts = BTreeSet::new();
        self.review.revision.is_some_and(|n| n > 0)
            && check_id("rule", rule).is_ok()
            && check_id("path", path).is_ok()
            && (1..=MAX_STAGES).contains(&stages.len())
            && stages.iter().all(|s| {
                check_id("stage", &s.stage).is_ok()
                    && names.insert(&s.stage)
                    && s.seq > 0
                    && receipts.insert(s.seq)
                    && hub::Seat::from_key(&s.seat).is_ok()
                    && crate::evidence::family(&s.family)
                    && hub::is_model(&s.model)
            })
    }

    fn validate(&self, repo: &str) -> Result<()> {
        let a = &self.ask;
        let s = &self.staged;
        ensure!(
            a.repo == repo
                && a.under_way
                && a.revision > 0
                && hub::is_id(&a.request)
                && a.pr > 0
                && a.pr == s.pr
                && a.head == s.head
                && s.main != s.head
                && s.merge != s.main
                && s.merge != s.head
                && [&s.merge, &s.main, &s.head, &s.tree, &self.mark]
                    .iter()
                    .all(|id| hub::is_head(id) && id.bytes().any(|b| b != b'0'))
                && self.valid_success(),
            "invalid landing record"
        );
        Ok(())
    }
}

pub struct Journal {
    record: Record,
    revision: Revision,
}

impl Journal {
    pub fn record(&self) -> &Record {
        &self.record
    }

    pub async fn reload(h: &dyn Hub, repo: &str) -> Result<Option<Self>> {
        let Some(doc) = h.doc_get(&key(repo)?).await? else {
            return Ok(None);
        };
        ensure!(
            doc.value.is_object()
                && doc.value["ask"].is_object()
                && doc.value["staged"].is_object()
                && doc.value["review"]["outcome"]["holds"]["stages"]
                    .as_array()
                    .is_some_and(|rows| rows.iter().all(serde_json::Value::is_object)),
            "invalid journal shape"
        );
        let record: Record = serde_json::from_value(doc.value)?;
        record.validate(repo)?;
        Ok(Some(Self {
            record,
            revision: doc.revision,
        }))
    }

    /// The final review decision, made with dispatch's inputs. A refusal
    /// leaves no push authority. A restart can only reconcile a saved attempt.
    pub async fn prepare(
        h: &dyn Hub,
        ask: LandAsk,
        staged: Staged,
        mark: String,
        policy: Result<&PolicyDoc, &str>,
        facts: &Checked<'_>,
    ) -> Result<Self> {
        let t = facts.target;
        ensure!(
            t.repo == ask.repo
                && t.pr == ask.pr
                && t.issue == ask.pr
                && t.head == staged.head
                && t.main == staged.main,
            "review target changed"
        );
        let review = judge(policy, &facts.change, &facts.receipts);
        ensure!(review.holds(), "{review}");
        let record = Record {
            ask,
            staged,
            mark,
            review,
            state: State::Dispatched,
        };
        let repo = &record.ask.repo;
        record.validate(repo)?;
        let name = key(repo)?;
        let value = serde_json::to_value(&record)?;
        let revision = match Self::reload(h, repo).await? {
            None => h.doc_create(&name, value).await?,
            Some(old) => {
                ensure!(
                    matches!(old.record.state, State::Finished | State::Missed),
                    "outstanding landing"
                );
                ensure!(old.record.mark != record.mark, "spent mark");
                ensure!(
                    old.record.state != State::Finished
                        || old.record.staged.merge != record.staged.merge,
                    "already landed"
                );
                h.doc_update(&name, value, old.revision).await?
            }
        };
        Ok(Self { record, revision })
    }

    async fn save(&mut self, h: &dyn Hub, state: State) -> Result<()> {
        let next = Record {
            state,
            ..self.record.clone()
        };
        self.revision = h
            .doc_update(
                &key(&next.ask.repo)?,
                serde_json::to_value(&next)?,
                self.revision,
            )
            .await?;
        self.record = next;
        Ok(())
    }

    /// Preserve the obligation to publish across a restart. The event's
    /// deterministic id makes repeating publication safe before finish.
    pub async fn recover(&mut self, h: &dyn Hub, remote: &Remotes) -> Result<Option<&Record>> {
        if self.record.state == State::Dispatched {
            let (_, landed) = remote.resume(&self.record.staged).await?;
            self.save(h, if landed { State::Landed } else { State::Missed })
                .await?;
        } else if self.record.state == State::Landed {
            ensure!(
                remote.on_primary(&self.record.staged).await?,
                "saved landing missing from primary"
            );
        }
        Ok((self.record.state == State::Landed).then_some(&self.record))
    }

    pub async fn finish(&mut self, h: &dyn Hub) -> Result<()> {
        ensure!(
            self.record.state == State::Landed,
            "no landed record to finish"
        );
        self.save(h, State::Finished).await
    }
}
