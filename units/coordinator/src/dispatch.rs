//! Dispatch, from routing/cap.rs. A revision of one private document fences
//! admission across tasks. Write the reservation before asking, then keep
//! the same step, request and note ids through redelivery.
use crate::{
    Binding, Complexity, Pool, Request, Rules, Snapshot, Task, Work, Worker,
    events::{Fact, Step, fact},
};
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use hgl_ai_kit::{
    Answer, Check, Ctx, Draft, Handled, Hub, HubError, Message, Reply, Revision, Running, Service,
    State, Unit, settings::HubSettings,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc};

const KEY: &str = "doc.coordinator.pool";
const RULES: &str = "doc.rules.rules";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub hub: HubSettings,
    pub families: BTreeMap<String, String>,
    pub bind_seconds: u32,
}

/// The worker stays in parts up to the note transport (#2493).
#[async_trait]
pub trait Notes: Send + Sync {
    async fn send(&self, hub: &dyn Hub, worker: &Worker, note: Draft) -> Result<()>;
}

pub struct Dispatch {
    pub families: BTreeMap<String, String>,
    pub bind_seconds: u32,
    pub notes: Arc<dyn Notes>,
}

#[derive(Default, Serialize, Deserialize)]
struct Journal {
    open: Vec<(Task, Work)>,
    // Until the bridge document is visible, keep the binding that was asked.
    reservations: Vec<(Worker, Binding)>,
    pending: Option<Step>,
    through: u64,
}

impl Journal {
    async fn load(hub: &dyn Hub) -> Result<(Self, Option<Revision>)> {
        match hub.doc_get(KEY).await? {
            Some(doc) => Ok((serde_json::from_value(doc.value)?, Some(doc.revision))),
            None => Ok((Self::default(), None)),
        }
    }

    async fn save(&self, hub: &dyn Hub, rev: Option<Revision>) -> Result<Revision> {
        let value = serde_json::to_value(self)?;
        Ok(match rev {
            None => hub.doc_create(KEY, value).await?,
            Some(r) => hub.doc_update(KEY, value, r).await?,
        })
    }
}

async fn documents(hub: &dyn Hub, prefix: &str) -> Result<Vec<Value>> {
    let mut values = Vec::new();
    for name in hub.doc_keys(prefix).await? {
        values.push(
            hub.doc_get(&name)
                .await?
                .context("document moved during admission")?
                .value,
        );
    }
    Ok(values)
}

async fn rules(hub: &dyn Hub) -> Result<Rules> {
    Ok(serde_json::from_value(
        hub.doc_get(RULES)
            .await?
            .context("no rules document")?
            .value,
    )?)
}

impl Dispatch {
    pub async fn start(self, service: Service) -> Result<Running, HubError> {
        service
            .consume(&[
                "evt.forge.issue",
                "evt.bridge.turn",
                "evt.roles.done",
                "evt.lander.landed",
            ])
            .start(self)
            .await
    }

    async fn finish(
        &self,
        hub: &dyn Hub,
        journal: &mut Journal,
        revision: Revision,
    ) -> Result<Revision> {
        let step = journal.pending.as_ref().context("missing step")?;
        let decision = step.decision_event();
        let published = hub.fetch(&step.id()).await?;
        if let Some(m) = &published {
            ensure!(
                m.env.sender == hub.identity()
                    && m.env.kind == decision.kind
                    && m.env.about == decision.about
                    && m.body == decision.body,
                "decision id already used"
            );
        } else if step.choice.is_ok() {
            let until = hub.clock().now() + chrono::Duration::seconds(self.bind_seconds.into());
            let request = step.bind();
            let id = request.id.clone().unwrap();
            let Answer::Reply(answer) = hub.request(request, until).await? else {
                bail!("binding unanswered")
            };
            let (reply_id, reply) = Reply::of(&answer.body).context("invalid bridge reply")?;
            ensure!(
                id == reply_id && reply.state == State::Done,
                "bind not done: {:?}",
                reply.reason
            );
        }
        if published.is_none() {
            hub.publish(decision).await?;
        }
        if step.choice.is_ok() {
            self.notes.send(hub, &step.worker, step.note()).await?;
        }
        journal.through = step.trigger;
        journal.pending = None;
        journal.save(hub, Some(revision)).await
    }

    async fn recommend(
        &self,
        hub: &dyn Hub,
        worker: &Worker,
        class: Complexity,
        s: &mut Snapshot,
    ) -> Result<Result<crate::Recommendation, String>> {
        let rules = rules(hub).await?;
        for doc in documents(hub, "doc.bridge.seat.").await? {
            s.seat(doc)?;
        }
        // A newer binding replaces our reservation. A re-read cannot count both.
        s.pending.retain(|w, b| {
            !s.workers
                .get(w)
                .is_some_and(|h| h.cleared || h.last_number >= b.number)
        });
        for pr in documents(hub, "doc.state.pr.").await? {
            let repo = pr["repo"].as_str().context("missing repo")?;
            s.pulls
                .entry(repo.into())
                .or_default()
                .insert(pr["number"].as_u64().context("missing PR")?);
        }
        let usage = documents(hub, "doc.usage.account.")
            .await?
            .into_iter()
            .map(serde_json::from_value)
            .collect::<Result<Vec<_>, _>>()?;
        let pool = Pool {
            rules: &rules,
            families: &self.families,
            snapshot: s,
            usage: &usage,
            now: hub.clock().now(),
        };
        Ok(pool.recommend(worker, class, Request::Bind, None))
    }

    async fn ready(
        &self,
        hub: &dyn Hub,
        t: Task,
        class: Complexity,
        trigger: u64,
        s: &mut Snapshot,
    ) -> Result<Option<Step>> {
        let mut queued = None;
        for doc in documents(hub, "doc.state.task.").await? {
            let task: Task = serde_json::from_value(doc.clone())?;
            if let Some(n) = doc["pr"]["number"].as_u64() {
                s.task_prs.insert(task.clone(), n);
            }
            if task == t {
                ensure!(
                    doc["folded"]["place"]
                        .as_u64()
                        .is_some_and(|p| p >= trigger),
                    "state has not folded labels"
                );
                queued = Some(
                    doc["queue"].is_object()
                        && doc.get("closed_at").is_none()
                        && doc.get("landed").is_none(),
                );
            }
        }
        if s.ended(&t) || !queued.context("waiting for the task document")? {
            return Ok(None);
        }
        let worker = t.worker("impl");
        let choice = self.recommend(hub, &worker, class, s).await?;
        if let Ok(pick) = &choice {
            s.pending.insert(worker.clone(), pick.binding.clone());
        }
        Ok(Some(Step {
            trigger,
            worker,
            class,
            choice,
        }))
    }

    async fn handle_fact(&self, hub: &dyn Hub, m: &Message, fact: Fact) -> Result<()> {
        let (mut journal, mut revision) = Journal::load(hub).await?;
        if journal.pending.is_some() {
            revision = Some(self.finish(hub, &mut journal, revision.unwrap()).await?);
        }
        // Label changes are ordered. A late unskipped writer or completion
        // still contributes its fact, even after a newer assignment.
        if matches!(fact, Fact::Labelled(..)) && m.place.seq <= journal.through {
            return Ok(());
        }
        let mut snapshot = Snapshot {
            tasks: journal.open.into_iter().collect(),
            pending: journal.reservations.into_iter().collect(),
            ..Snapshot::default()
        };
        match fact {
            Fact::Turn => snapshot.record_turn(&m.body)?,
            Fact::Closed(task) => snapshot.tasks.entry(task).or_default().ended = true,
            Fact::Done(w, ask) => {
                if let Some(asks) = snapshot
                    .tasks
                    .get_mut(&w.task)
                    .and_then(|work| work.asks.get_mut(&w.role))
                {
                    asks.remove(&ask);
                }
            }
            Fact::Labelled(t, Some(class)) => {
                snapshot.tasks.entry(t.clone()).or_default().class = Some(class);
                journal.pending = self
                    .ready(hub, t, class, m.place.seq, &mut snapshot)
                    .await?;
            }
            Fact::Labelled(_, None) | Fact::Other => return Ok(()),
        }
        snapshot
            .pending
            .retain(|w, _| !snapshot.tasks.get(&w.task).is_some_and(|work| work.ended));
        journal.reservations = snapshot.pending.into_iter().collect();
        journal.open = snapshot.tasks.into_iter().collect();
        if journal.pending.is_none() && m.env.kind == "evt.forge.issue" {
            journal.through = journal.through.max(m.place.seq);
        }
        let revision = journal.save(hub, revision).await?;
        if journal.pending.is_some() {
            self.finish(hub, &mut journal, revision).await?;
        }
        Ok(())
    }
}

#[async_trait]
impl Unit for Dispatch {
    async fn checks(&self, ctx: &Ctx) -> Vec<Check> {
        let check = match rules(ctx.hub.as_ref()).await {
            Ok(r)
                if r.tasks_in_hand.is_some()
                    && r.mix
                        .iter()
                        .flat_map(|row| &row.models)
                        .all(|o| self.families.contains_key(&o.model)) =>
            {
                Check::ok("pool", "configured")
            }
            _ => Check::fail(
                "pool",
                "incomplete rules or model families",
                "check rules and coordinator settings",
            ),
        };
        vec![check]
    }
    async fn handle(&self, ctx: &Ctx, m: &Message) -> Handled {
        let fact = match fact(m) {
            Ok(f) => f,
            Err(e) => return Handled::Refused(e.to_string()),
        };
        match self.handle_fact(ctx.hub.as_ref(), m, fact).await {
            Ok(()) => Handled::Done,
            Err(e) => Handled::Stuck(e.to_string()),
        }
    }
}
