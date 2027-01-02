//! The reviews that are out and that nothing has changed for (#8287). The regular round
//! and an allowance that is back look at each open review. Most wait for their reviewer,
//! and a route of one finds again what the last one found. So a route that saved nothing
//! leaves what it went by, and the next look passes over the review while that is the
//! same.
//!
//! A reviewer whose account is spent, signed out or held can be replaced, so such a
//! review is always routed. An offer that was away can come before the one that was
//! taken, so a review is routed again once any that its route went without is back. A
//! change of another task moves no request that is out.
//!
//! All of it is read before the route, so what changes meanwhile shows at the next look.
//! What is away is read after it too: it can have gone in between.
//! It is kept in memory alone: a fresh process routes each review once.
use super::reading::lock;
use super::*;
use crate::{LandingSettings, UsageRecord, allowance::Offered, tuning::Tuning};
use std::sync::Arc;

/// What the route of a review that is out goes by (`Row::review_rests`).
pub(super) struct Inputs {
    row: Arc<Row>,
    /// The documents of its seats, and state's of the task.
    seats: Vec<Arc<Doc>>,
    state: Vec<Arc<Doc>>,
    /// The repository's main, and what the lander's queue has of the pull request.
    main: Value,
    queue: Vec<Value>,
    /// The reviewers of the mix that no work could go to.
    away: Arc<BTreeSet<Offered>>,
    shared: Arc<Shared>,
}

/// The same for each review of one look.
struct Shared {
    rules: Arc<Rules>,
    landing: LandingSettings,
    tuning: Tuning,
    questions: Arc<Questions>,
}

fn held(a: &[Arc<Doc>], b: &[Arc<Doc>]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| Arc::ptr_eq(a, b))
}

impl Inputs {
    fn same(&self, now: &Self) -> bool {
        let (a, b) = (&self.shared, &now.shared);
        Arc::ptr_eq(&self.row, &now.row)
            && held(&self.seats, &now.seats)
            && held(&self.state, &now.state)
            && self.main == now.main
            && self.queue == now.queue
            && self.away.is_subset(&now.away)
            && a.rules.at() == b.rules.at()
            && a.tuning == b.tuning
            && a.landing == b.landing
            && Arc::ptr_eq(&a.questions, &b.questions)
    }
}

/// Main as a review goes by it, and the lander's asks by pull request. None: the queue
/// cannot be read, which the route of each review has to say.
async fn lands(hub: &dyn Hub, repo: &str) -> Result<Option<(Value, BTreeMap<u64, Vec<Value>>)>> {
    let main = hub.doc_get(&routing::main_key(repo)?).await?;
    let main = main.map_or(Value::Null, |d| routing::tips(&d.value));
    let queue = format!("doc.lander.queue.{}", token(repo)?);
    let mut asks = BTreeMap::<_, Vec<_>>::new();
    if let Some(queue) = hub.doc_get(&queue).await? {
        if landing::readable(&queue, repo).is_err() {
            return Ok(None);
        }
        for ask in queue.value["asks"].as_array().into_iter().flatten() {
            if let Some(pr) = ask["pr"].as_u64() {
                asks.entry(pr).or_default().push(ask.clone());
            }
        }
    }
    Ok(Some((main, asks)))
}

/// The offers of a review that usage or a sign-out holds back.
fn away(
    rules: &Rules,
    usage: &[UsageRecord],
    signed_out: &BTreeSet<allowance::Login>,
    now: Time,
) -> BTreeSet<Offered> {
    let reviews = |role: &str| role == "review" || role.starts_with("review-");
    rules.spent_for(reviews, usage, signed_out, now)
}

impl Handling<'_> {
    /// The reviews that are out and that nothing has changed for since their last route,
    /// and what the other ones that are out go by now. This event is of `own`.
    pub(super) async fn still(
        &self,
        hub: &dyn Hub,
        own: Option<&Task>,
    ) -> Result<(BTreeSet<Task>, BTreeMap<Task, Inputs>)> {
        let (mut still, mut others) = (BTreeSet::new(), BTreeMap::new());
        let Some((rows, _)) = self.reading.rows(hub).await? else {
            return Ok((still, others));
        };
        let out = rows.into_iter().filter(|row| own != Some(&row.task));
        let out: Vec<_> = out.filter(|row| row.review_rests().is_some()).collect();
        // Those that it does not put back are of no open review any more.
        let mut before = std::mem::take(&mut *lock(&self.kept.still));
        if out.is_empty() {
            return Ok((still, others));
        }
        let rules = self.reading.rules(hub).await?.rules.clone();
        let usage = self.reading.usage(hub).await?;
        let signed_out = allowance::signed_out(hub).await?;
        let now = hub.clock().now();
        let away = Arc::new(away(&rules, &usage, &signed_out, now));
        let shared = Arc::new(Shared {
            rules,
            landing: self.landing.clone(),
            tuning: self.tuning.get(),
            questions: self.reading.questions(hub).await?,
        });
        let serves = |worker: &Worker, b: &Binding| {
            let (Some(account), Some(model)) = (b.account.clone(), b.model.clone()) else {
                return false;
            };
            let held = &shared.rules.dispatch_hold;
            !held.covers(worker, &b.host, Some(&account))
                && shared
                    .rules
                    .usable(&Offered { account, model }, &usage, &signed_out, now)
        };
        let seats = self.reading.seat_documents(hub).await?;
        let tasks = self.reading.task_docs(hub).await?;
        let mut repos = BTreeMap::new();
        let mut kept = BTreeMap::new();
        for row in out {
            let Some((pr, worker, binding)) = row.review_rests() else {
                continue;
            };
            let serves = serves(worker, binding);
            let task = row.task.clone();
            if !repos.contains_key(&task.repo) {
                repos.insert(task.repo.clone(), lands(hub, &task.repo).await?);
            }
            let Some((main, asks)) = &repos[&task.repo] else {
                continue;
            };
            let inputs = Inputs {
                seats: seats.held(&task),
                state: tasks.of(&task),
                main: main.clone(),
                queue: asks.get(&pr).cloned().unwrap_or_default(),
                away: away.clone(),
                shared: shared.clone(),
                row,
            };
            let before = before.remove(&task).filter(|_| serves);
            if before.is_some_and(|before| before.same(&inputs)) {
                still.insert(task.clone());
                kept.insert(task, inputs);
            } else {
                others.insert(task, inputs);
            }
        }
        *lock(&self.kept.still) = kept;
        Ok((still, others))
    }

    /// The task was routed to its end by these inputs. If that saved nothing, the next
    /// look need not do it again.
    pub(super) async fn rests(&self, hub: &dyn Hub, task: &Task, mut inputs: Inputs) -> Result<()> {
        if Arc::ptr_eq(&self.reading.row(hub, task).await?, &inputs.row) {
            let usage = self.reading.usage(hub).await?;
            let signed_out = allowance::signed_out(hub).await?;
            let now = hub.clock().now();
            let gone = away(&inputs.shared.rules, &usage, &signed_out, now);
            if !gone.is_subset(&inputs.away) {
                inputs.away = Arc::new(&*inputs.away | &gone);
            }
            lock(&self.kept.still).insert(task.clone(), inputs);
        }
        Ok(())
    }
}
