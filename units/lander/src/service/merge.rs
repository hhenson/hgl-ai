//! The way `merge` (#4306): the operator lands one named head whatever evidence it
//! lacks. The receiver checks it as any landing, but for the evidence.
use super::*;
use crate::journal::{Ended, Over};
use hgl_ai_kit::clock::utc_stamp;
use tokio::sync::oneshot::{self, error::TryRecvError};

/// The workspace of each repository whose override is not settled yet, for the kit's
/// next repeat.
type Held = BTreeMap<String, Remotes>;

/// Where the answer to a [Job] comes.
pub(super) type Answer = oneshot::Receiver<Result<Option<Changed>>>;

/// Each `merge` that was not over when the front stopped waiting for it, with the time
/// of that. The time that the front waited for others since does not count: the kit could
/// not ask again then.
#[derive(Default)]
pub(super) struct Late(BTreeMap<String, (Time, Answer)>);

impl Late {
    /// `None` also where it ended without an answer, or with "not yet": that one is
    /// worth another job at once.
    fn take(&mut self, id: &str) -> Option<Answer> {
        let (_, mut answered) = self.0.remove(id)?;
        match answered.try_recv() {
            Ok(Ok(None)) | Err(TryRecvError::Closed) => None,
            Ok(done) => {
                let (answer, answered) = oneshot::channel();
                let _ = answer.send(done);
                Some(answered)
            }
            Err(TryRecvError::Empty) => Some(answered),
        }
    }

    /// The front waited this long for one override.
    fn held(&mut self, span: chrono::Duration) {
        for (at, _) in self.0.values_mut() {
            *at += span;
        }
    }

    /// The kit may never ask for an ID again, so those from before `since` go.
    fn keep(&mut self, id: &str, answered: Answer, now: Time, since: Time) {
        self.0.retain(|_, (at, _)| *at >= since);
        self.0.insert(id.into(), (now, answered));
    }
}

/// One request on its way from the front to [Lander::merges].
pub(super) struct Job {
    request: Message,
    over: Override,
    answer: oneshot::Sender<Result<Option<Changed>>>,
}

/// The head to land, as the forge has it now.
struct Plan {
    ask: LandAsk,
    staged: Staged,
    receiver: String,
    visit: String,
    over: Over,
}

/// What the operator named.
struct Named<'a> {
    repo: &'a str,
    pr: u64,
    head: &'a str,
    request: &'a Message,
    over: &'a Override,
    reason: String,
}

/// The answer to a `skip-merge` that is done.
fn set_aside(repo: &str, skip: &follow::Skip) -> Changed {
    let follow::Skip { event, pr, why, .. } = skip;
    Changed {
        set_aside: vec![format!("the merge event {event} of {repo}#{pr}: {why}")],
        ..Default::default()
    }
}

/// The answer to an override that ended.
fn answer(ended: &Ended) -> Result<Changed> {
    let Ended::Landed(merged) = ended else {
        anyhow::bail!("an operator set the attempt of this override aside");
    };
    let line = |l: &Value| {
        let text = |k: &str| l[k].as_str().unwrap_or_default().to_owned();
        format!("{}: {}", text("name"), text("status"))
    };
    Ok(Changed {
        set_aside: merged.unmet.iter().map(line).collect(),
        after: Some(json!({
            "merge_commit":merged.merge,
            "previous_main":merged.previous_main
        })),
        ..Default::default()
    })
}

/// Keep the workspace for the next repeat, where the push is not settled. One with a
/// command that was cut short can hold a lock, so the next repeat has a new one.
fn keep(held: &mut Held, lane: Lane, settled: &Option<Changed>) {
    if settled.is_none()
        && let Some(remotes) = lane.remotes
        && !remotes.ws.was_cut()
    {
        held.insert(lane.repo, remotes);
    }
}

impl Lander {
    /// The front's part. The judge is not `Send`, so it runs beside the landing loops
    /// and never in the kit's task, which waits for `override_wait_seconds` only. `None`:
    /// not yet, also where those do not run.
    pub(super) async fn hand_over(&self, req: &Message, ov: &Override) -> Result<Option<Changed>> {
        let id = &req.env.id;
        let late = self.late.lock().expect("overrides").take(id);
        let mut answered = match late {
            Some(answered) => answered,
            None if self.merging.try_lock().is_ok() => {
                return match permitted(&self.settings.current(), req, ov) {
                    Ok(_) => Ok(None),
                    Err(e) => self.barred(req, ov, e).await,
                };
            }
            None => {
                let (answer, answered) = oneshot::channel();
                let job = Job {
                    request: req.clone(),
                    over: ov.clone(),
                    answer,
                };
                if self.jobs.send(job).is_err() {
                    return Ok(None);
                }
                answered
            }
        };
        let figures = self.settings.current().figures;
        let from = self.now();
        let until = from + seconds(figures.override_wait_seconds);
        let clock = self.hub.clock();
        let ended = tokio::select! {
            biased;
            // Unanswered: the loops ended in the middle of it.
            answer = &mut answered => Some(answer.unwrap_or(Ok(None))),
            () = clock.until(until) => None,
        };
        let now = self.now();
        let mut late = self.late.lock().expect("overrides");
        late.held(now - from);
        ended.unwrap_or_else(|| {
            let since = now - seconds(figures.override_late_seconds);
            late.keep(id, answered, now, since);
            Ok(None)
        })
    }

    /// This request cannot be done now, for this reason: the settings do not allow it, or
    /// there is no Git workspace. What it did before that is its answer all the same.
    async fn barred(
        &self,
        req: &Message,
        ov: &Override,
        why: anyhow::Error,
    ) -> Result<Option<Changed>> {
        let Some(repo) = ov.item.repo.as_deref() else {
            return Err(why);
        };
        if ov.way == SKIP_MERGE {
            let done = follow::skipped_by(self.hub.as_ref(), repo, &req.env.id, &self.mended).await;
            return match done {
                Ok(Some(skip)) => Ok(Some(set_aside(repo, &skip))),
                Err(e) if lease_lost(&e) => Ok(None),
                Ok(None) | Err(_) => Err(why),
            };
        }
        let hub = self.hub.as_ref();
        // Before the override is looked for: a renewal can come between.
        let unread = Journal::is_unread(hub, repo).await;
        match Journal::of_override(hub, repo, &req.env.id).await {
            Ok(Some(Some(ended))) => answer(&ended).map(Some),
            // The repository's loop settles it.
            Ok(Some(None)) => Ok(None),
            Err(e) if lease_lost(&e) => Ok(None),
            Ok(None) | Err(_) => refused_unless(unread, why),
        }
    }

    /// Serve each `merge` and `skip-merge`, one at a time. [Self::work] runs it beside the loops.
    pub async fn merges(&self) -> Result<()> {
        let mut jobs = self.merging.lock().await;
        let mut held = Held::new();
        while let Some(job) = jobs.recv().await {
            let done = match job.over.way == SKIP_MERGE {
                true => self.skip_merge(&job.request, &job.over).await,
                false => self.merge(&job.request, &job.over, &mut held).await,
            };
            // The front can be gone. Its request comes again.
            let _ = job.answer.send(done);
        }
        anyhow::bail!("no override can come any more")
    }

    /// The way `skip-merge` (hgl-ai#4375): the merges after one that cannot be recorded are
    /// recorded again. It writes only the lander's own document, and states no landing but
    /// where the merge can be recorded after all, which refuses it. `None`: the hub failed,
    /// and the kit asks again.
    async fn skip_merge(&self, req: &Message, ov: &Override) -> Result<Option<Changed>> {
        let s = self.settings.current();
        let (file, repo) = match permitted(&s, req, ov) {
            Ok(allowed) => allowed,
            Err(e) => return self.barred(req, ov, e).await,
        };
        let named = follow::Named {
            pr: ov.item.pr.context("missing pull request")?,
            event: ov.item.id.as_deref().context("missing merge event")?,
            request: &req.env.id,
        };
        // The next start reads the new EVT from its beginning.
        if self.same_evt().await.is_err_and(|e| e.is::<Remade>()) {
            return Ok(None);
        }
        let by = match follow::is_followed(&file, repo) {
            true => follow::By::Followed,
            false => follow::By::Owner,
        };
        // In a workspace of its own: a fault of the loop's is no reason to set one aside.
        let remotes = self.own_remotes(repo, &s, None).await?;
        let r = self.repo(repo);
        let done = {
            // No look runs beside it.
            let _slot = r.slot.lock().await;
            let hub = self.hub.as_ref();
            let skip = follow::skip(hub, &remotes, &file, repo, by, named, &self.mended);
            Box::pin(skip).await
        };
        match done {
            Err(e) if lease_lost(&e) => {
                let why = redact(&format!("{e:#}"));
                tracing::warn!(repo, request = %req.env.id, %why, "merge event not set aside yet");
                Ok(None)
            }
            // Also after a refusal, as the merge can be recorded by now.
            done => {
                self.poke(Some(repo));
                done.map(|skip| Some(set_aside(repo, &skip)))
            }
        }
    }

    /// `None`: its push is not settled yet, or the lander has a fault of its own. The
    /// kit then asks again, and the front is free meanwhile. An error is the refusal.
    async fn merge(
        &self,
        req: &Message,
        ov: &Override,
        held: &mut Held,
    ) -> Result<Option<Changed>> {
        // It goes, unless this repeat settles nothing either.
        let earlier = ov.item.repo.as_deref().and_then(|repo| held.remove(repo));
        let s = self.settings.current();
        let (_, repo) = match permitted(&s, req, ov) {
            Ok(allowed) => allowed,
            Err(e) => return self.barred(req, ov, e).await,
        };
        let named = Named {
            repo,
            pr: ov.item.pr.context("missing pull request")?,
            head: ov.item.head.as_deref().context("missing head")?,
            request: req,
            over: ov,
            // One line, as evt.lander.landed.v1 has it.
            reason: ov.reason.split_whitespace().collect::<Vec<_>>().join(" "),
        };
        ensure!(!named.reason.is_empty(), "the override gives no reason");
        // Its event would be of the EVT that is gone. The next start takes it up.
        if self.same_evt().await.is_err_and(|e| e.is::<Remade>()) {
            return Ok(None);
        }
        // The repository's loop can have settled it since. That needs no Git.
        let known = Journal::of_override(self.hub.as_ref(), repo, &req.env.id).await;
        if let Ok(Some(Some(ended))) = known {
            self.poke(Some(repo));
            return answer(&ended).map(Some);
        }
        // In a workspace of its own: the repository's loop can be at work.
        let again = earlier.is_some();
        let mut lane = Lane::new(repo.to_owned());
        lane.remotes = match self.own_remotes(repo, &s, earlier).await {
            Ok(remotes) => Some(remotes),
            // An earlier run can have landed it, or left its push open.
            Err(e) => return self.barred(req, ov, e).await,
        };
        // It can have landed before the lander stopped.
        if let Some(settled) = self.settled(&s, &lane, &named).await? {
            keep(held, lane, &settled);
            return Ok(settled);
        }
        if again {
            // A try that fails is final, so none rests on what an earlier one left.
            lane.remotes = Some(self.own_remotes(repo, &s, None).await?);
        }
        let mut active = s;
        let mut why = String::new();
        let mut tries = 0;
        loop {
            // They can have changed since the last try.
            let current = self.settings.current();
            if tries >= current.figures.override_merge_tries {
                break;
            }
            tries += 1;
            let (file, _) = permitted(&current, req, ov)?;
            let target_changed = current.forge != active.forge || current.mirror != active.mirror;
            if target_changed || current.figures.git_seconds != active.figures.git_seconds {
                lane.remotes = Some(
                    self.own_remotes(repo, &current, lane.remotes.take())
                        .await?,
                );
                if target_changed {
                    lane.visits = None;
                }
            }
            active = current;
            let tried = match self.plan(&mut lane, &active, &file, &named).await {
                Ok(plan) => self.push(&active, &lane, &named, plan).await,
                Err(e) => Err(e),
            };
            match tried {
                Ok(()) => {}
                Err(e) if lease_lost(&e) || e.is::<Remade>() => {
                    self.note(repo, Some(format!("override {}: {e:#}", req.env.id)));
                    keep(held, lane, &None);
                    return Ok(None);
                }
                // The head moved, or it conflicts. Or the last attempt blocks, and the
                // command past that stays whole.
                Err(e) if e.is::<Unmet>() || e.is::<Stuck>() => return Err(e),
                Err(e) => why = format!("{e:#}"),
            }
            if let Some(settled) = self.settled(&active, &lane, &named).await? {
                keep(held, lane, &settled);
                return Ok(settled);
            }
        }
        anyhow::bail!("it did not land: {why}")
    }

    /// Settle the last push against git, and see whether this override has its answer.
    /// The outer `None`: it has none, and no push is open.
    async fn settled(
        &self,
        s: &Settings,
        lane: &Lane,
        named: &Named<'_>,
    ) -> Result<Option<Option<Changed>>> {
        let remotes = lane.remotes.as_ref().context("no Git remotes")?;
        let (repo, id) = (named.repo, named.request.env.id.as_str());
        let r = self.repo(repo);
        let mut slot = r.slot.lock().await;
        let open = match self.journal(&mut slot, repo, &s.figures).await {
            Ok(journal) => journal.outstanding(),
            // It can have landed, also where the saved queue cannot be read.
            Err(e) if unknown(&e) => return Ok(Some(None)),
            Err(e) => return Err(e),
        };
        // Only settling a push moves the mark. Else the loop's own stays good.
        slot.fenced &= !open;
        let journal = slot.journal.as_mut().context("no journal")?;
        let show = |j: &Journal| self.show_count(repo, j);
        let done = self.settle(journal, remotes, show).await;
        self.show_count(repo, journal);
        if let Err(mut e) = done {
            let own = journal.overriding() == Some(id);
            let lost = lease_lost(&e);
            if journal.outstanding()
                && !lost
                && let Ok(now) = remotes.identity().await
            {
                e = journal.stuck(&e, &now).into();
            }
            self.let_go(repo, &mut slot).await;
            if own || lost {
                self.note(repo, Some(format!("override {id}: {e:#}")));
                return Ok(Some(None));
            }
            return Err(match e.is::<Stuck>() {
                true => e,
                false => e.context("an earlier landing is not settled"),
            });
        }
        let Some(ended) = journal.ended(id) else {
            return Ok(None);
        };
        let changed = answer(ended)?;
        r.news.send_modify(|n| *n += 1);
        Ok(Some(Some(changed)))
    }

    /// The merge of the named head onto `main` as it is now, and all that it lacks.
    async fn plan(
        &self,
        lane: &mut Lane,
        s: &Settings,
        file: &Value,
        named: &Named<'_>,
    ) -> Result<Plan> {
        let (repo, pr, head) = (named.repo, named.pr, named.head);
        let remotes = lane.remotes.as_ref().context("no Git remotes")?;
        let answer = remotes.ask(Some((pr, &[]))).await?;
        let source = answer.source.context("the receiver named no source")?;
        if source.head != head {
            let why = format!("the pull request head moved to {}", source.head);
            return Err(gone("BLOCKED", why));
        }
        let main = remotes.ws.remote_ref(&remotes.forge, MAIN).await?;
        let main = main.context("main is absent")?;
        let staged = remotes.stage(pr, &main, head, self.now()).await?;
        let merge = staged.merge.as_str();
        let units = follow::touched(&remotes.ws, file, repo, (main.as_str(), merge)).await?;
        // Evidence that cannot be read holds up no override. A hub that is away does.
        let task = match self.task_now(repo, pr).await {
            // Nor does one of an EVT that is gone: the next start takes it up.
            Err(e) if passes(&e) || e.is::<Remade>() => return Err(e),
            Err(e) => {
                tracing::warn!(repo, pr, why = %redact(&format!("{e:#}")), "task not known");
                None
            }
            Ok(task) => task,
        };
        // Else the open ask for this head names it.
        let task = match task {
            None => self.asked_task(repo, pr, head).await,
            task => task,
        };
        let id = &named.request.env.id;
        let ask = LandAsk {
            repo: repo.into(),
            pr,
            issue: task.filter(|task| *task != pr),
            head: head.into(),
            // Of the request, so that each try says the same.
            asked_at: Time::from_timestamp(named.request.env.time.timestamp(), 0)
                .context("no time")?,
            request: id.clone(),
            revision: 1,
            under_way: true,
        };
        let most = self.settings.current().figures.override_judge_seconds;
        let (clock, until) = (self.hub.clock(), self.now() + seconds(most));
        let looked = tokio::select! {
            biased;
            looked = self.look(lane, s, &ask, None,None) => Some(looked),
            () = clock.until(until) => None,
        };
        let (through, judged) = match looked {
            Some(Ok((_, view, mut judged))) => {
                // In what is left of the time. The judgement itself stands without it.
                let confirmed = tokio::select! {
                    biased;
                    () = Box::pin(self.confirm_minimum(&mut judged)) => true,
                    () = clock.until(until) => false,
                };
                if !confirmed {
                    judged.standing.minimum = None;
                }
                (view.newest(), Ok(judged.standing))
            }
            Some(Err(e)) => (0, Err(format!("not judged: {e:#}"))),
            None => {
                // Cut short, it can have left a lock in the workspace.
                let remotes = self.own_remotes(repo, s, None).await?;
                let again = remotes.stage(pr, &main, head, self.now()).await?;
                ensure!(again == staged, "the staged merge changed");
                lane.remotes = Some(remotes);
                lane.visits = None;
                (0, Err("not judged in time".into()))
            }
        };
        let standing = judged.unwrap_or_else(|why: String| {
            let mut none = Standing::default();
            none.take::<()>(1, Err(on(1, why)));
            none
        });
        let by = &named.request.env.sender;
        let judgement = standing.judgement_at(&ask.head, through, Some(main.as_str()));
        let doc = judgement.document(repo, pr, ask.issue, None, 1);
        ensure!(
            schema::accepts("doc.lander.judgement.v1", &doc),
            "invalid land judgement"
        );
        let mut body = judgement.status(&crate::judgement::Told {
            ask: &ask,
            word: standing.word.as_deref(),
            units: &units,
            place: (1, 1),
        });
        Batch::read(self.hub.as_ref(), repo, s.figures.batch)
            .await
            .show(&mut body);
        // It has no place in the queue.
        body.as_object_mut().context("no status")?.remove("queue");
        body["lines"][7]["record"] = json!(format!(
            "override {id} by {by} at {}: what is unmet is set aside",
            utc_stamp(ask.asked_at)
        ));
        ensure!(
            schema::accepts("evt.lander.status.v1", &body),
            "invalid land status"
        );
        let report = Report::new(doc, body, &standing);
        let r = self.repo(repo);
        if let Err(e) = self.tell_override(&r, s, &ask, report).await {
            let why = redact(&e.to_string());
            tracing::warn!(repo, pr, %why, "status of an override not sent");
        }
        Ok(Plan {
            over: Over {
                by: by.clone(),
                reason: named.reason.clone(),
                unmet: standing.unmet(),
                units,
            },
            ask,
            staged,
            receiver: answer.receiver,
            visit: source.visit,
        })
    }

    /// The task of the open ask for this head.
    async fn asked_task(&self, repo: &str, pr: u64, head: &str) -> Option<u64> {
        let r = self.repo(repo);
        let slot = r.slot.lock().await;
        let mut asks = slot.journal.as_ref()?.queue().asks().iter();
        let ask = asks.find(|a| a.pr == pr && a.head == head)?;
        Some(ask.task())
    }

    /// Ahead of each ask that waits, and after a landing that is under way.
    async fn push(&self, s: &Settings, lane: &Lane, named: &Named<'_>, plan: Plan) -> Result<()> {
        let remotes = lane.remotes.as_ref().context("no Git remotes")?;
        let repo = plan.ask.repo.clone();
        let r = self.repo(&repo);
        let mut slot = r.slot.lock().await;
        let journal = self.journal(&mut slot, &repo, &s.figures).await?;
        ensure!(!journal.outstanding(), "an earlier landing is not settled");
        slot.fenced = false;
        let journal = slot.journal.as_mut().context("no journal")?;
        // Asked last before the mark moves, and again before `main` does.
        let allowed = || {
            let s = self.settings.current();
            permitted(&s, named.request, named.over).map(drop)
        };
        let mark = remotes.advance_mark_if(&allowed).await?;
        let answered = (plan.receiver.as_str(), plan.visit.as_str());
        let (ask, staged, over) = (plan.ask, plan.staged, plan.over);
        let sent = journal
            .dispatch_over(remotes, ask, staged, mark, answered, over, &allowed)
            .await;
        if sent.as_ref().is_err_and(lease_lost) {
            self.let_go(&repo, &mut slot).await;
        }
        sent
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(second: i64) -> Time {
        Time::from_timestamp(second, 0).unwrap()
    }

    #[test]
    fn a_kept_answer_is_given_and_a_kept_not_yet_is_not() {
        let mut late = Late::default();
        let mut keep = |id: &str| {
            let (answer, answered) = oneshot::channel();
            late.keep(id, answered, at(0), at(0));
            answer
        };
        let (refused, not_yet, open) = (keep("refused"), keep("not-yet"), keep("open"));
        drop(keep("gone"));
        assert!(refused.send(Err(anyhow::anyhow!("no"))).is_ok());
        assert!(not_yet.send(Ok(None)).is_ok());
        let mut refused = late.take("refused").expect("a refusal");
        assert!(matches!(refused.try_recv(), Ok(Err(e)) if e.to_string() == "no"));
        assert!(late.take("not-yet").is_none());
        assert!(late.take("gone").is_none());
        let mut under_way = late.take("open").expect("a job under way");
        assert!(open.send(Ok(None)).is_ok());
        assert!(matches!(under_way.try_recv(), Ok(Ok(None))));
        assert!(late.0.is_empty());
    }

    #[test]
    fn an_answer_that_nobody_asks_for_goes() {
        let mut late = Late::default();
        for (id, now) in [("a", 0), ("b", 60), ("c", 100)] {
            late.keep(id, oneshot::channel().1, at(now), at(now - 60));
        }
        assert_eq!(late.0.keys().collect::<Vec<_>>(), ["b", "c"]);
    }

    #[test]
    fn the_time_that_the_front_waits_for_others_does_not_count() {
        let mut late = Late::default();
        late.keep("a", oneshot::channel().1, at(0), at(-60));
        for (id, now) in [("b", 120), ("c", 240)] {
            late.held(seconds(120));
            late.keep(id, oneshot::channel().1, at(now), at(now - 60));
        }
        assert_eq!(late.0.keys().collect::<Vec<_>>(), ["a", "b", "c"]);
    }
}
