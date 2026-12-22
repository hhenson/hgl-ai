//! The service record, private to the lander. One outstanding dispatch per repo.
//! The queue and record share a kit lease. The Git mark fences remote pushes.
use crate::{
    landing::{Remotes, Staged},
    queue::{self, LandAsk, Queue, Withdrawal},
    review_judge::{Judgement, Outcome},
    review_policy::{MAX_STAGES, check_id},
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Draft, Hub, Lease, Message, Time, fenced_write, hub, lock_acquire, lock_get};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::Arc;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct GateUnit {
    pub unit: String,
    pub platforms: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub ask: LandAsk,
    pub staged: Staged,
    /// The authoritative primary's identity. A copy can share its marks.
    primary: String,
    pub mark: String,
    pub unit: GateUnit,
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

    fn require_primary(&self, remote: &Remotes) -> Result<()> {
        ensure!(
            remote.primary_id()? == self.primary,
            "attempt is not bound to this primary"
        );
        Ok(())
    }

    fn validate(&self, repo: &str) -> Result<()> {
        let a = &self.ask;
        let s = &self.staged;
        ensure!(
            a.repo == repo
                && a.under_way
                && a.revision > 0
                && hub::is_id(&a.request)
                && hub::is_id(&self.primary)
                && a.pr > 0
                && a.issue.is_none_or(|i| i > 0 && i != a.pr)
                && a.pr == s.pr
                && a.head == s.head
                && s.main != s.head
                && s.merge != s.main
                && s.merge != s.head
                && [&s.merge, &s.main, &s.head, &s.tree, &self.mark]
                    .iter()
                    .all(|id| crate::git::full_head(id))
                && self.valid_success(),
            "invalid landing record"
        );
        self.landed()?;
        Ok(())
    }
}

mod gate;
mod landed;
pub use gate::{Gate, Work};
pub(crate) use gate::{current_visit, platforms};

/// The last entry an override dropped. The kit can run the way again.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
struct Dropped {
    by: String,
    ask: LandAsk,
}

/// The active entry, a pending withdrawal and the attempt share the same
/// lease revision. A takeover fences even a delayed write from an old holder.
pub struct Journal {
    hub: Arc<dyn Hub>,
    lease: Lease,
    repo: String,
    queue: Queue,
    attempt: Option<Record>,
    dropped: Option<Dropped>,
    published: bool,
}

impl Journal {
    pub async fn acquire(
        hub: Arc<dyn Hub>,
        repo: &str,
        holder: &str,
        ttl: chrono::Duration,
    ) -> Result<Self> {
        let name = format!("doc.lander.dispatch.{}", queue::token(repo)?);
        let lease = lock_acquire(hub.clone(), &name, holder, ttl).await?;
        let restored = Self::restore(repo, lease.value()).and_then(|(queue, attempt)| {
            let dropped = lease.value().get("dropped").cloned().unwrap_or_default();
            Ok((queue, attempt, serde_json::from_value(dropped)?))
        });
        let (queue, attempt, dropped) = match restored {
            Ok(state) => state,
            Err(err) => {
                lease.release().await?;
                return Err(err);
            }
        };
        let mut journal = Self {
            hub,
            lease,
            repo: repo.into(),
            queue,
            attempt,
            dropped,
            published: false,
        };
        if let Err(err) = journal.publish_queue().await {
            journal.release().await?;
            return Err(err);
        }
        Ok(journal)
    }

    /// When the lease that another holder has now ends.
    pub async fn held_until(hub: &dyn Hub, repo: &str) -> Result<Option<Time>> {
        let name = format!("doc.lander.dispatch.{}", queue::token(repo)?);
        Ok(lock_get(hub, &name).await?.map(|r| r.until))
    }

    fn restore(repo: &str, value: &Value) -> Result<(Queue, Option<Record>)> {
        if value == &json!({}) {
            return Ok((Queue::new(repo)?, None));
        }
        let queue = Queue::restore(repo, value)?;
        let raw = value.get("attempt").context("missing dispatch state")?;
        let attempt: Option<Record> = serde_json::from_value(raw.clone())?;
        ensure!(
            serde_json::to_value(&attempt)? == *raw,
            "invalid journal shape"
        );
        if let Some(record) = &attempt {
            record.validate(repo)?;
        }
        Self::check_front(&queue, attempt.as_ref())?;
        Ok((queue, attempt))
    }

    fn check_front(queue: &Queue, attempt: Option<&Record>) -> Result<()> {
        let active = queue.active();
        let expected = attempt
            .filter(|r| matches!(r.state, State::Dispatched | State::Landed))
            .map(|r| &r.ask);
        ensure!(active == expected, "attempt does not match active entry");
        Ok(())
    }

    pub fn queue(&self) -> &Queue {
        &self.queue
    }
    pub fn record(&self) -> Option<&Record> {
        self.attempt.as_ref()
    }
    pub async fn release(self) -> Result<bool> {
        Ok(self.lease.release().await?)
    }
    pub async fn refresh(&mut self) -> Result<()> {
        self.lease.refresh().await?;
        if !self.published {
            self.publish_queue().await?;
        }
        Ok(())
    }

    async fn confirm(&self) -> Result<()> {
        let name = self.lease.name();
        ensure!(
            lock_get(self.hub.as_ref(), name).await?.as_ref() == Some(self.lease.record())
                && self
                    .hub
                    .doc_get(name)
                    .await?
                    .is_some_and(|d| d.revision == self.lease.revision()),
            "lost dispatch lease"
        );
        Ok(())
    }

    // Read the public revision *before* confirming the private lease. A
    // takeover always replaces that revision, even if the view is unchanged,
    // so a delayed update from the former holder cannot undo it.
    async fn publish_queue(&mut self) -> Result<()> {
        let key = queue::public_key(&self.repo)?;
        let previous = self.hub.doc_get(&key).await?;
        self.confirm().await?;
        if self.lease.value() == &json!({}) {
            // Even an empty view after a drop has spent request IDs.
            // Never recreate the journal from a public view.
            ensure!(previous.is_none(), "public queue without dispatch history");
        } else if let Some(doc) = previous {
            let view = self.queue.document();
            self.hub.doc_update(&key, view, doc.revision).await?;
        } else {
            self.hub.doc_create(&key, self.queue.document()).await?;
        }
        self.published = true;
        Ok(())
    }

    async fn save(&mut self, queue: Queue, attempt: Option<Record>) -> Result<()> {
        Self::check_front(&queue, attempt.as_ref())?;
        let mut value = serde_json::to_value(&queue)?;
        value["attempt"] = json!(attempt);
        if let Some(dropped) = &self.dropped {
            value["dropped"] = json!(dropped);
        }
        let token = self.lease.revision();
        fenced_write(&mut self.lease, token, value).await?;
        self.queue = queue;
        self.attempt = attempt;
        self.published = false;
        self.publish_queue().await
    }

    pub async fn enqueue(&mut self, msg: &Message, intake: Time) -> Result<()> {
        let mut queue = self.queue.clone();
        queue.apply(msg, intake)?;
        if queue == self.queue {
            // A replay can owe the public write after the fenced save.
            // Never renew the entry or extend the lease here.
            return if self.published {
                self.confirm().await
            } else {
                self.publish_queue().await
            };
        }
        self.save(queue, self.attempt.clone()).await
    }

    pub async fn withdraw(&mut self, item: &Value) -> Result<Withdrawal> {
        let mut queue = self.queue.clone();
        let action = queue.withdraw(item)?;
        self.save(queue, self.attempt.clone()).await?;
        Ok(action)
    }

    /// [Self::withdraw] for the override `by`. The kit can run a way again
    /// after a crash, when the entry it dropped is gone: the answer stands.
    pub async fn drop_ask(&mut self, by: &str, item: &Value) -> Result<(LandAsk, Withdrawal)> {
        if let Some(done) = self.dropped.clone().filter(|d| d.by == by) {
            let action = match self.queue.asks().contains(&done.ask) {
                true => Withdrawal::Reconcile,
                false => Withdrawal::Removed,
            };
            return Ok((done.ask, action));
        }
        let ask = self.queue.asks().iter().find(|a| a.matches_item(item));
        let ask = ask.context("entry changed")?.clone();
        let before = self.dropped.replace(Dropped {
            by: by.into(),
            ask: ask.clone(),
        });
        match self.withdraw(item).await {
            Ok(action) => Ok((ask, action)),
            Err(e) => {
                self.dropped = before;
                Err(e)
            }
        }
    }

    /// State the refusal once, then let the entry go. After an interruption
    /// between the two the event stands, whatever would be judged now.
    pub async fn refuse(&mut self, ask: &LandAsk, event: Draft) -> Result<()> {
        let mut queue = self.queue.clone();
        queue.refuse(ask)?;
        self.refresh().await?;
        let id = event.id.clone().context("missing refusal id")?;
        if self.hub.fetch(&id).await?.is_none() {
            self.hub.publish(event).await?;
        }
        self.save(queue, self.attempt.clone()).await
    }

    /// Re-read the retained policy under the lease. Save the exact review,
    /// task, gate and one-use Git mark before the only push of this attempt.
    /// On any ambiguous result the next action is recovery, never a resend.
    pub async fn dispatch(
        &mut self,
        remote: &Remotes,
        staged: Staged,
        mark: String,
        gate: &Gate<'_>,
        current_evt: impl AsyncFn() -> Result<u64>,
    ) -> Result<()> {
        // Before any write. Later attempts stay on the original primary.
        let primary = remote.primary_id()?.to_owned();
        if let Some(old) = &self.attempt {
            old.require_primary(remote)?;
            remote.bound(&old.mark).await?;
        }
        self.refresh().await?;
        let mut queue = self.queue.clone();
        let ask = queue
            .asks()
            .iter()
            .find(|a| a.pr == staged.pr && a.head == staged.head)
            .context("not queued")?
            .clone();
        let active = queue.begin(&ask)?;
        let (decision, _) = gate
            .check(
                self.hub.as_ref(),
                remote,
                &ask,
                &staged,
                &mark,
                &current_evt,
            )
            .await?;
        if let Some(old) = &self.attempt {
            ensure!(old.mark != mark, "spent mark");
            ensure!(
                old.state != State::Finished || old.staged.merge != staged.merge,
                "already landed"
            );
        }
        let record = Record {
            ask: active,
            staged,
            primary,
            mark,
            review: decision.review.clone(),
            unit: decision.unit.clone(),
            state: State::Dispatched,
        };
        record.validate(&self.repo)?;
        record.require_primary(remote)?;
        remote.receiver(record.staged.pr)?;
        self.save(queue, Some(record.clone())).await?;
        self.refresh().await?;
        let (current, facts) = gate
            .check(
                self.hub.as_ref(),
                remote,
                &record.ask,
                &record.staged,
                &record.mark,
                &current_evt,
            )
            .await?;
        ensure!(current == decision, "landing decision changed");
        remote
            .accept(&record.staged, &record.mark, async || {
                let hub = self.hub.clone();
                let rules = current
                    .before_acceptance(hub.as_ref(), &facts, gate.settings)
                    .await?;
                self.refresh().await?;
                crate::tier::require_current(gate.events, gate.passed, current_evt().await?)?;
                // The documents are read last, so a write during the tail
                // read or any earlier read changes a revision here.
                current.unchanged(hub.as_ref()).await?;
                current.settled(gate.settings, &rules, &record.ask.repo, hub.clock().now())?;
                // After the blocking settings read and immediately before
                // submission. A former holder stops here even before a
                // successor advances the mark.
                self.require_held()
            })
            .await?;
        Ok(())
    }

    /// The local deadline, without a read. A takeover still needs the
    /// mark fence for a write already in flight.
    fn require_held(&self) -> Result<()> {
        ensure!(
            self.hub.clock().now() < self.lease.record().until,
            "lost dispatch lease"
        );
        Ok(())
    }

    /// Fence a possibly delayed push before settling the saved attempt.
    /// A landed entry remains active until its original decision is published.
    pub async fn recover(&mut self, remote: &Remotes) -> Result<Option<&Record>> {
        // Another primary, even a copy holding the saved mark and old
        // main, cannot establish a miss. Leave the journal untouched.
        if let Some(record) = &self.attempt
            && matches!(record.state, State::Dispatched | State::Landed)
        {
            record.require_primary(remote)?;
        }
        self.refresh().await?;
        let Some(mut record) = self.attempt.clone() else {
            return Ok(None);
        };
        match record.state {
            State::Dispatched => {
                let (_, landed) = remote
                    .resume(&record.staged, &record.mark, &record.primary)
                    .await?;
                let mut queue = self.queue.clone();
                if landed {
                    record.state = State::Landed;
                } else {
                    queue.settle(&record.ask, false)?;
                    record.state = State::Missed;
                }
                self.save(queue, Some(record)).await?;
            }
            State::Landed => {
                remote.bound(&record.mark).await?;
                ensure!(
                    remote.on_primary(&record.staged).await?,
                    "saved landing missing from primary"
                );
                self.refresh().await?;
            }
            State::Missed | State::Finished => return Ok(None),
        }
        Ok(self.attempt.as_ref().filter(|r| r.state == State::Landed))
    }

    pub async fn finish(&mut self, remote: &Remotes) -> Result<()> {
        let mut record = self
            .recover(remote)
            .await?
            .context("no landed record to finish")?
            .clone();
        let event = record.landed()?;
        let id = event.id.as_deref().context("missing landing id")?;
        let mut prior = self.hub.fetch(id).await?;
        if prior.is_none() {
            let sent = self.hub.publish(event.clone()).await?;
            if sent.duplicate {
                prior = Some(
                    self.hub
                        .fetch(id)
                        .await?
                        .context("missing duplicate event")?,
                );
            }
        }
        if let Some(prior) = prior {
            ensure!(
                prior.env.id == id
                    && prior.place.stream == hub::EVENTS
                    && prior.env.sender == "lander"
                    && prior.env.kind == event.kind
                    && prior.env.v == event.v
                    && prior.env.about == event.about
                    && prior.body == event.body,
                "conflicting landed event"
            );
        }
        let mut queue = self.queue.clone();
        queue.settle(&record.ask, true)?;
        record.state = State::Finished;
        self.save(queue, Some(record)).await
    }
}
