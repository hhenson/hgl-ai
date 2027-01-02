use super::*;

/// What a gate stands on that depends on asks ahead of it.
pub(super) enum Above {
    On(Planned),
    /// It cannot be asked for yet, and why. `stands`: a later ask is to stand on it.
    Waits {
        why: String,
        stands: bool,
    },
}

pub(super) enum Next {
    Waits,
    /// Something changed: look at the whole queue again.
    Again,
}

enum StageOutcome {
    Done(Box<Judged>),
    Ready(Box<StagedJudge>),
}

struct StagedJudge {
    j: Judged,
    staged: Staged,
    unit: String,
    clean: Result<()>,
    gate: Result<()>,
}

impl Lander {
    /// Ask the receiver for the visit of each head that Forge has told of
    /// since the last look. Keep the queued refusals even on error so
    /// withdrawn work can drain without allowing any new work. A scoped
    /// look leaves unknown visits outside the scope for the next look.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn see(
        &self,
        seen: &mut Option<Visits>,
        repo: &str,
        remotes: &Remotes,
        asks: &[(LandAsk, (usize, usize))],
        own: Own<'_>,
        unanswered: &mut BTreeSet<u64>,
        conflicts: &BTreeSet<u64>,
        only: Option<&BTreeSet<u64>>,
    ) -> Result<()> {
        let known = self.visits(seen, repo).await?.pulls();
        let (pulls, through) = {
            let mut history = self.evidence.read();
            (history.told(repo, &known).await?, history.whole_through())
        };
        let known = self.visits(seen, repo).await?;
        if let Err(e) = known.forget(|pr| pulls.get(&pr) == Some(&None)).await {
            *seen = None;
            return Err(e);
        }
        let evt = known.evt().await?;
        let mut unseen = Ok(());
        let mut skipped = false;
        let open = pulls.into_iter().filter_map(|(pr, told)| Some((pr, told?)));
        for (pr, told) in open {
            let known = self.visits(seen, repo).await?;
            if known.knows(pr, told, &evt) {
                continue;
            }
            if conflicts.contains(&pr) || only.is_some_and(|only| !only.contains(&pr)) {
                skipped = true;
                continue;
            }
            let queued = asks.iter().any(|(ask, _)| ask.pr == pr);
            if !known.refused(pr, told, &evt) {
                let asked = self.asked(seen, repo, remotes, (pr, &[]), told, own).await;
                let Err(mut e) = asked else { continue };
                // Without a receiver the others need no question.
                let receiver = remotes.identity().await?;
                let refusal = e.downcast_ref::<NoAnswer>();
                if unseen.is_ok()
                    && refusal.is_some_and(NoAnswer::missing_repository)
                    && Self::confirms_base(remotes, &receiver, pr, asks).await?
                {
                    // Preserve the observation cutoff even if this round
                    // completes a rebuild. The miss itself stays retryable.
                    self.visits(seen, repo).await?.missing_fork(pr, told, &evt);
                    // The base may have recovered between questions.
                    if !queued {
                        continue;
                    }
                    let retry = self.asked(seen, repo, remotes, (pr, &[]), told, own);
                    let Err(err) = retry.await else { continue };
                    let no = err.downcast_ref::<NoAnswer>();
                    if no.is_some_and(NoAnswer::missing_repository) {
                        unanswered.insert(pr);
                        continue;
                    }
                    e = err;
                }
                let refusal = e.downcast_ref::<NoAnswer>().filter(|no| no.lasts(pr));
                if refusal.is_none() {
                    unseen = Err(e.context(format!("the visit of #{pr} is not known")));
                    continue;
                }
                tracing::warn!(repo, pr, "the receiver does not answer about it");
                if let Err(e) = self.visits(seen, repo).await?.refuse(pr, told, &evt).await {
                    *seen = None;
                    return Err(e);
                }
            }
            if queued {
                unanswered.insert(pr);
            }
        }
        unseen?;
        if skipped {
            return Ok(());
        }
        if let Err(e) = self.visits(seen, repo).await?.sure(through).await {
            *seen = None;
            return Err(e);
        }
        Ok(())
    }

    pub(super) async fn visits<'a>(
        &self,
        seen: &'a mut Option<Visits>,
        repo: &str,
    ) -> Result<&'a mut Visits> {
        if seen.is_none() {
            let visits = Visits::load(self.hub.clone(), repo).await?;
            if let Some((name, how)) = visits.mended() {
                self.mended.add(name, how);
            }
            *seen = Some(visits);
        }
        Ok(seen.as_mut().expect("visits"))
    }

    /// Ask the receiver about a pull request and these issues: the head of
    /// its source branch, and what an attempt binds. Ask before reading the
    /// evidence, so that the receiver refuses a later change.
    pub(super) async fn asked(
        &self,
        seen: &mut Option<Visits>,
        repo: &str,
        remotes: &Remotes,
        about: (u64, &[u64]),
        told: u64,
        own: Own<'_>,
    ) -> Result<(String, Asked)> {
        let answer = remotes.ask(Some(about)).await?;
        self.observe(seen, repo, about, told, own, answer, None)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn observe(
        &self,
        seen: &mut Option<Visits>,
        repo: &str,
        about: (u64, &[u64]),
        told: u64,
        own: Own<'_>,
        answer: crate::attempt::Answer,
        made: Option<Time>,
    ) -> Result<(String, Asked)> {
        let source = answer.source.context("the receiver named no source")?;
        let known = self.visits(seen, repo).await?;
        // Use the receiver's live head, never an old push delivered again.
        // Save the visit only once all pending owners have been told.
        if !known.same_visit(about.0, &source.visit) || told > 0 {
            let facts = self.evidence.read().of_pull(repo, about.0).await?;
            self.cancellations
                .replaced(
                    &self.hub,
                    repo,
                    about.0,
                    (&source.head, own.train_tip, own.sent),
                    &facts,
                    &self.settings.current().figures,
                )
                .await?;
        }
        let after = match known
            .note_observed(
                about.0,
                &source.visit,
                told,
                &source.head,
                source.moved,
                made,
            )
            .await
        {
            Ok(after) => after,
            Err(e) => {
                *seen = None;
                return Err(e);
            }
        };
        let began = known.began(about.0).context("missing visit")?;
        let made = match made {
            Some(made) => made,
            None => known.evt().await?.created,
        };
        let moved = known.move_bound(about.0, made);
        let asked = Asked {
            receiver: answer.receiver,
            trail: known.trail(about.0).to_vec(),
            visit: source.visit,
            facts: source.facts,
            issues: about.1.to_vec(),
            after,
            began,
            moved,
        };
        Ok((source.head, asked))
    }

    /// Ask the receiver, read the evidence and judge. It decides nothing.
    pub(super) async fn look(
        &self,
        lane: &mut Lane,
        s: &Settings,
        ask: &LandAsk,
        path_failure: Option<(String, anyhow::Error)>,
        survey: Option<&crate::journal::Survey>,
    ) -> Result<(Result<Asked, String>, View, Judged)> {
        self.look_inner(lane, s, ask, path_failure, survey, false)
            .await
    }

    /// Judge a Ready head that has no open land ask: no merge is staged and no gate is asked.
    async fn look_ready(
        &self,
        lane: &mut Lane,
        s: &Settings,
        ask: &LandAsk,
    ) -> Result<(Result<Asked, String>, View, Judged)> {
        self.look_inner(lane, s, ask, None, None, true).await
    }

    async fn look_inner(
        &self,
        lane: &mut Lane,
        s: &Settings,
        ask: &LandAsk,
        path_failure: Option<(String, anyhow::Error)>,
        survey: Option<&crate::journal::Survey>,
        unasked: bool,
    ) -> Result<(Result<Asked, String>, View, Judged)> {
        let remotes = lane.remotes.as_ref().context("no Git remotes")?;
        // The task and the closing issues, whose labels and state count. The
        // receiver always covers the pull request itself.
        let full = s.full(&ask.repo);
        let (issues, own) = match survey {
            Some(scan) => risk::subjects(scan.risks[&ask.pr].as_ref(), &full, ask.pr),
            None => risk::issues(self.hub.as_ref(), &ask.repo, &full, ask.pr).await?,
        };
        let named: Vec<_> = own.into_iter().collect();
        let own = Own {
            train_tip: lane.train_tip.as_deref(),
            sent: &lane.sent,
        };
        let answer = match survey {
            Some(scan) => match &scan.answers[&ask.pr] {
                Ok(answer) => {
                    let made = self.evidence.read().made();
                    self.observe(
                        &mut lane.visits,
                        &lane.repo,
                        (ask.pr, &named),
                        0,
                        own,
                        answer.clone(),
                        Some(made),
                    )
                    .await
                }
                Err(why) => Err(anyhow::Error::msg(why.clone())),
            },
            None => {
                self.asked(
                    &mut lane.visits,
                    &lane.repo,
                    remotes,
                    (ask.pr, &named),
                    0,
                    own,
                )
                .await
            }
        };
        let asked = match answer {
            Ok((head, asked)) if head == ask.head => Ok(asked),
            Ok((head, _)) => Err(format!("the source branch is at {head}")),
            Err(e) => Err(format!("{e:#}")),
        };
        let timed = asked.as_ref().is_ok_and(|a| a.moved.is_some());
        let (view, task) = self
            .read_change(lane, ask, issues, timed, survey.map(|scan| &scan.selected))
            .await?;
        let said = asked.as_ref().map_err(String::as_str);
        // Leave stack space for dispatch in the same round.
        let mut judged = self
            .judge_with(
                lane,
                s,
                ask,
                said,
                (&view, task),
                path_failure,
                survey,
                unasked,
            )
            .await?;
        judged.batch = Some(lane.batch);
        judged.onward = judged.standing.minimum.is_some().then(|| view.onward());
        Ok((asked, view, judged))
    }

    pub(super) async fn read_change(
        &self,
        lane: &mut Lane,
        ask: &LandAsk,
        issues: risk::Issues,
        timed: bool,
        selected: Option<&crate::history::Selection>,
    ) -> Result<(View, Option<u64>)> {
        let target = Target {
            repo: &ask.repo,
            issue: ask.task(),
            pr: ask.pr,
            head: &ask.head,
            main: "",
        };
        let lost = self.evidence.read().lost();
        let turns = match lost {
            Some(lost) => {
                let turns = loss::turns(self.hub.as_ref(), &lost, &ask.repo, ask.task()).await?;
                Some((lost, turns))
            }
            None => None,
        };
        let (mut view, task, made) = {
            let mut history = self.evidence.read();
            let view = history
                .view_past(target, issues, turns.as_ref(), selected)
                .await?;
            (
                view,
                history.task_of(&ask.repo, ask.pr).await?,
                history.made(),
            )
        };
        if timed {
            view.restore_visit_times(self.hub.as_ref(), made).await?;
        }
        if selected.is_none() {
            let read = lane.mains.read(self.hub.as_ref(), &lane.repo, &self.mended);
            Box::pin(read).await?;
        }
        lane.unread |= !lane.mains.whole();
        Ok((view, task))
    }

    /// Why this judgement cannot end the ask: it was made against an older `main` than the
    /// head merged, or that is not known yet. Forge can have told of the merge since.
    pub(super) async fn unsure(
        &self,
        lane: &mut Lane,
        ask: &LandAsk,
        judged: &Judged,
    ) -> Result<Option<String>> {
        if !judged.fetched || judged.standing.end().is_none() {
            return Ok(None);
        }
        let main = judged.main.as_deref().context("missing main")?;
        let mut compared: Option<BTreeSet<String>> = None;
        for _ in 0..COMPARISONS {
            let read = lane.mains.read(self.hub.as_ref(), &lane.repo, &self.mended);
            Box::pin(read).await?;
            if !lane.mains.whole() {
                break;
            }
            // Only a merge that came since the comparison calls for another, so other
            // events hold up nothing.
            let known = lane.known_mains();
            let is_old = |of: &BTreeSet<String>| known.iter().all(|main| of.contains(*main));
            if compared.as_ref().is_some_and(is_old) {
                return Ok(None);
            }
            let remotes = lane.remotes.as_ref().context("no Git remotes")?;
            match remotes.newer_main(main, &ask.head, &known).await {
                Ok(Some(newer)) => return Ok(Some(older_main(main, &newer))),
                Ok(None) => {}
                Err(e) if e.is::<Unmet>() => return Ok(Some(e.to_string())),
                Err(e) => return Err(e),
            }
            compared = Some(known.into_iter().map(str::to_owned).collect());
        }
        lane.unread = true;
        Ok(Some(UNREAD.into()))
    }

    pub(super) async fn fresh_decision(
        &self,
        lane: &mut Lane,
        ask: &LandAsk,
        view: &mut View,
        judged: &Judged,
    ) -> Result<bool> {
        if view.extend(self.hub.as_ref(), self.newest().await?).await? {
            return Ok(false);
        }
        if self.unsure(lane, ask, judged).await?.is_some() {
            lane.unread = true;
            return Ok(false);
        }
        Ok(true)
    }

    /// True only when this decision removed the exact queue entry.
    pub(super) async fn terminal(
        &self,
        r: &Repo,
        s: &Settings,
        ask: &LandAsk,
        judged: &Judged,
        end: End,
        why: &str,
    ) -> Result<bool> {
        let mut body = refused(ask, end, why, judged.main.as_deref());
        if end.kind == "CONFLICT"
            && end.failure == "blocked"
            && let Some(member) = &judged.blocking_member
        {
            body["blocking_member"] = json!(member);
        }
        let lacked = judged.standing.lacked();
        if !lacked.is_empty() {
            body["ids"] = json!(lacked);
        }
        ensure!(
            schema::accepts("evt.lander.refused.v1", &body),
            "invalid refusal"
        );
        self.refuse(r, s, ask, body).await
    }

    pub(super) async fn consider(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        ask: &LandAsk,
        place: (usize, usize),
        ahead: &mut Ahead,
    ) -> Result<Next> {
        self.same_evt().await?;
        let (asked, mut view, mut judged) = self.look(lane, s, ask, None, None).await?;
        if let Some(why) = self.unsure(lane, ask, &judged).await? {
            judged = Judged {
                batch: judged.batch,
                through: judged.through,
                main: judged.main.take(),
                ..Default::default()
            };
            judged.standing.take::<()>(1, Err(on(1, why)));
        }
        let asked = asked.as_ref().map_err(String::as_str);
        judged.standing.word = lane.words.get(&ask.request).cloned();
        let wide = judged
            .change
            .as_ref()
            .is_some_and(|c| plan::is_area(&c.unit));
        // A wide ask whose gate has already begun (work running or a proof passed on this main)
        // may finish even after `wide.hours` ends or `wide.at_once` falls.
        let begun = judged.running || !judged.work.is_empty();
        if judged.running {
            // After a restart no reply tells of it.
            let rows = lane.gates.iter().filter(|row| row.request == ask.request);
            let at = rows.map(|row| (row.request.clone(), row.main.clone()));
            lane.taken.extend(at);
        }
        let fresh_repository = plan::whole(&judged.rows) && !begun && !judged.gate_failed;
        if fresh_repository
            && judged.standing.end().is_none()
            && judged.gating
            && lane.batch.limit() == 0
        {
            judged.standing.replace(5, on(5, lane.batch.held()));
            judged.unplanned();
            judged.stands = false;
        }
        if wide && judged.standing.end().is_none() && !begun && judged.gating {
            let wide_cfg = self.settings.for_repo(&lane.repo).wide;
            let now = self.now();
            let only_gate_pre = !judged.standing.holds() && judged.standing.join_gate();
            let defer = if wide_cfg.at_once == 0 {
                Some(WIDE_HELD.into())
            } else if let Some(until) = wide_cfg.next_open(now) {
                Some(format!(
                    "no build yet: kit/ and contracts/ landings wait until {} \
                     (wide.hours is {} UTC)",
                    hgl_ai_kit::clock::utc_stamp(until),
                    wide_cfg.hours
                ))
            } else if only_gate_pre {
                let busy = ahead.wide_busy(&ask.request, judged.main.as_deref(), lane);
                if busy.len() >= wide_cfg.at_once as usize {
                    for (req, _, assumed) in &busy {
                        if *assumed {
                            ahead.wide_assumed.insert(req.clone());
                        }
                    }
                    let names = busy
                        .iter()
                        .map(|(_, pr, _)| format!("#{pr}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    Some(format!(
                        "no build yet: kit/ and contracts/ landings wait for {names} to land \
                         (wide.at_once is {})",
                        wide_cfg.at_once
                    ))
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(why) = defer {
                judged.standing.replace(5, on(5, why));
                judged.unplanned();
                judged.stands = false;
            }
        }
        let body = self.status_now(ask, &mut judged, place).await?;
        let end = judged.standing.end();
        let waits = end.is_none() && !judged.standing.holds();
        let only_gate = waits && judged.standing.join_gate();
        let lacks_gate = only_gate && judged.gating;
        // One that no builder takes is asked for again when that is due, and has no place: it
        // would keep that from those behind it for as long as its builder is away.
        let taken = !lane.untaken.contains(&ask.request);
        let untaken = judged.gating && !judged.running && !taken;
        let placed = lacks_gate && !untaken && ahead.left > 0;
        ahead.left -= u32::from(placed);
        let gates = placed || lacks_gate && untaken;
        ahead.wide_seen.insert(ask.request.clone());
        if wide && end.is_none() {
            let active = (begun && (judged.running || judged.standing.holds() || lacks_gate))
                || (gates && (!untaken || !judged.open.is_empty()));
            if active {
                lane.wide_idle.remove(&ask.request);
                ahead.wide_active.insert(ask.request.clone(), ask.pr);
                if begun {
                    ahead.wide_begun.insert(ask.request.clone());
                    if let Some(main) = &judged.main {
                        lane.wide_begun.insert(ask.request.clone(), main.clone());
                    }
                } else {
                    lane.wide_begun.remove(&ask.request);
                }
            } else {
                lane.wide_begun.remove(&ask.request);
                lane.wide_idle.insert(ask.request.clone());
                if ahead.wide_assumed.contains(&ask.request) {
                    ahead.wide_recheck = true;
                }
            }
        }
        let change = judged.change.take();
        if let Some(change) = &change {
            let ready = judged.standing.can_join();
            if end.is_none() && ready && judged.stands && !untaken {
                if lane.stack.most > 0
                    && let Some(staged) = &judged.staged
                {
                    ahead
                        .eligible
                        .insert(ask.request.clone(), (ask.clone(), staged.merge.clone()));
                }
                lane.stack.add(&ask.request, ask.pr, &ask.head, change);
            }
            lane.changes.insert(ask.request.clone(), change.clone());
        }
        // One that runs keeps its place, whatever the figure is now or the last reply was.
        // Without a builder that takes it, a gate can stay out for long.
        let next = gates && taken;
        // Behind another that waits, one that lacks a place, or waits for those under it, keeps
        // its order too. One whose gate cannot be planned gives up its turn here as well.
        let kept = lacks_gate || only_gate && judged.on_top;
        let behind = kept && taken && lane.stack.has_waiters();
        if lacks_gate && judged.running || next || behind {
            // A landing ends the round before its requests leave, so a new one goes first.
            let unsent = next && !judged.running && !judged.open.is_empty();
            lane.stack.wait(ask.pr, change.clone().filter(|_| !unsent));
        }
        // Judging took a while. A drop or a newer ask can have come since.
        if waits {
            if self.tell_if_open(lane, r, s, ask, body).await?.is_none() {
                return Ok(Next::Again);
            }
            if only_gate
                && lane.mark.is_some()
                && !lane.unread
                && let Some(tip) = judged.passed_stack.take()
                && let Some((_, under)) = &judged.base
                && let Some(main) = &judged.main
                && let Some(members) = ahead.members(under, &ask.request)
                && lane.stack.can_land(&members.asks, &lane.changes)
                && Box::pin(self.land_stack(lane, r, s, members, main, &tip)).await?
            {
                return Ok(Next::Again);
            }
            if gates && !judged.open.is_empty() {
                ahead.open.push(Asking {
                    ask: ask.clone(),
                    requests: judged.open,
                    base: judged.base,
                    held: judged.held.is_some(),
                    fresh_wide: wide && !begun,
                    fresh_repository,
                });
                return Ok(Next::Waits);
            }
            return not_taken(judged.held.filter(|_| gates));
        }
        if !self.still(r, s, ask).await? {
            return Ok(Next::Again);
        }
        // Until it has landed no later ask that is not independent of it does, whatever keeps
        // it from landing at this look.
        let held_up = match &end {
            Some(_) => None,
            None => {
                let why = lane.stack.held_up(change.as_ref());
                lane.stack.wait(ask.pr, change);
                why
            }
        };
        // The round has the trouble, and looks again after its wait.
        if end.is_none() && lane.mark.is_none() {
            // An earlier ask of this round can have used the mark up in vain.
            let why = lane.stuck.as_deref().unwrap_or(UNFENCED);
            judged.standing.gone |= lane.stuck.is_some();
            let body = judged.unproven(ask, place, why)?;
            self.tell(lane, r, s, ask, body).await?;
            return Ok(Next::Waits);
        }
        if let Some(why) = held_up {
            let body = judged.unproven(ask, place, &why)?;
            self.tell(lane, r, s, ask, body).await?;
            return Ok(Next::Waits);
        }
        // It is not ready before the forge has answered for this attempt.
        let said = match &end {
            Some(_) => body.clone(),
            None => {
                let why = lane.unproven.get(&ask.request);
                judged.unproven(ask, place, why.map_or(UNPROVEN, String::as_str))?
            }
        };
        self.tell(lane, r, s, ask, said).await?;
        // An end and a landing both rest on the whole record so far.
        if !self.fresh_decision(lane, ask, &mut view, &judged).await? {
            return Ok(Next::Waits);
        }
        if let Some((end, why)) = end {
            self.terminal(r, s, ask, &judged, end, &why).await?;
            return Ok(Next::Again);
        }
        self.land(lane, r, s, ask, asked, &view, judged, body, place)
            .await
    }

    /// The copy of the events is of the EVT that the hub has now.
    pub(super) async fn same_evt(&self) -> Result<()> {
        let made = self.evidence.read().made();
        self.of_evt(crate::history::same_evt(self.hub.as_ref(), made).await)
    }

    /// The EVT tail bounds what a judgement rests on. In an EVT made again it
    /// would be a low one, with nothing left to read before it.
    pub(super) async fn newest(&self) -> Result<u64> {
        let place = self.hub.events_tail().await?.seq;
        self.same_evt().await?;
        self.tail.fetch_max(place, Ordering::Relaxed);
        Ok(place)
    }

    /// A malformed turn cannot prove it belongs to another task.
    pub(super) async fn attempt_event(&self, seq: u64) -> Result<Message> {
        let place = Place::new(hub::EVENTS, seq);
        let m = self
            .hub
            .read_at(&place)
            .await?
            .with_context(|| format!("unreadable EVT {seq}"))?;
        ensure!(m.place == place, "wrong event at EVT {seq}");
        if m.env.kind == "evt.bridge.turn" {
            ensure!(
                crate::evidence::understood_turn(&m),
                "unreadable turn at EVT {seq}"
            );
        }
        Ok(m)
    }

    /// Whether the entry stands under a lease that is still ours.
    pub(super) async fn still(&self, r: &Repo, s: &Settings, ask: &LandAsk) -> Result<bool> {
        let mut slot = r.slot.lock().await;
        let journal = self.journal(&mut slot, &ask.repo, &s.figures).await?;
        if let Err(e) = journal.refresh().await {
            self.let_go(&ask.repo, &mut slot).await;
            return Err(e);
        }
        Ok(journal.queue().asks().contains(ask))
    }

    /// Judge every open pull request in `lane.repo` that has an active Ready and no open ask.
    /// Writes only `doc.lander.judgement.<repo>.<pr>`: no merge is staged, no gate asked, and
    /// no status event published.
    pub(super) async fn judge_ready(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        skip: &BTreeSet<u64>,
        trouble: &mut Option<String>,
    ) -> Result<()> {
        let ready = {
            let mut history = self.evidence.read();
            history.ready_pulls(&lane.repo, skip).await?
        };
        for (pr, issue, head) in ready {
            self.keep_lease(&lane.repo, r, s).await?;
            match Box::pin(self.consider_ready(lane, r, s, pr, issue, head)).await {
                Ok(()) => {}
                Err(e) if lease_lost(&e) || e.is::<Remade>() => return Err(e),
                Err(e) => {
                    trouble.get_or_insert(format!("{}#{pr}: {e:#}", lane.repo));
                }
            }
        }
        Ok(())
    }

    async fn consider_ready(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        pr: u64,
        issue: u64,
        head: String,
    ) -> Result<()> {
        self.same_evt().await?;
        let ask = LandAsk {
            repo: lane.repo.clone(),
            pr,
            issue: (issue != pr).then_some(issue),
            head,
            asked_at: Time::UNIX_EPOCH,
            request: String::new(),
            revision: 0,
            under_way: false,
        };
        let (_, _, mut judged) = self.look_ready(lane, s, &ask).await?;
        if let Some(why) = self.unsure(lane, &ask, &judged).await? {
            judged = Judged {
                batch: judged.batch,
                through: judged.through,
                main: judged.main.take(),
                ..Default::default()
            };
            judged.standing.take::<()>(1, Err(on(1, why)));
            judged.standing.mark_no_ask();
        }
        self.confirm_minimum(&mut judged).await;
        let doc = judged.unasked_document(&ask.repo, ask.pr, ask.issue, &ask.head)?;
        self.tell_ready(r, s, &ask.repo, ask.pr, doc).await?;
        Ok(())
    }

    /// Read git, the settings, the evidence and the gate. It writes only the
    /// staged merge on the second host.
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn judge<'f>(
        &'f self,
        lane: &'f mut Lane,
        s: &'f Settings,
        ask: &'f LandAsk,
        asked: Result<&'f Asked, &'f str>,
        seen: (&'f View, Option<u64>),
        path_failure: Option<(String, anyhow::Error)>,
        survey: Option<&'f crate::journal::Survey>,
    ) -> futures::future::BoxFuture<'f, Result<Judged>> {
        self.judge_with(lane, s, ask, asked, seen, path_failure, survey, false)
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn judge_with<'f>(
        &'f self,
        lane: &'f mut Lane,
        s: &'f Settings,
        ask: &'f LandAsk,
        asked: Result<&'f Asked, &'f str>,
        seen: (&'f View, Option<u64>),
        path_failure: Option<(String, anyhow::Error)>,
        survey: Option<&'f crate::journal::Survey>,
        unasked: bool,
    ) -> futures::future::BoxFuture<'f, Result<Judged>> {
        Box::pin(self.judge_inner(lane, s, ask, asked, seen, path_failure, survey, unasked))
    }

    #[allow(clippy::too_many_arguments)]
    async fn judge_inner(
        &self,
        lane: &mut Lane,
        s: &Settings,
        ask: &LandAsk,
        asked: Result<&Asked, &str>,
        seen: (&View, Option<u64>),
        path_failure: Option<(String, anyhow::Error)>,
        survey: Option<&crate::journal::Survey>,
        unasked: bool,
    ) -> Result<Judged> {
        let mut prepared = match self
            .stage_and_plan(lane, s, ask, asked, seen, path_failure, survey, unasked)
            .await?
        {
            StageOutcome::Done(mut j) => {
                j.through = seen.0.newest();
                if unasked {
                    j.standing.mark_no_ask();
                }
                return Ok(*j);
            }
            StageOutcome::Ready(prepared) => prepared,
        };
        let remotes = lane.remotes.as_ref().context("no Git remotes")?;
        let base = prepared.j.main.as_deref().context("main is absent")?;
        let stage = if unasked {
            Stage::Unasked {
                merge: &prepared.staged.merge,
            }
        } else {
            match &lane.train {
                Some(_) => Stage::Member {
                    base,
                    merge: &prepared.staged.merge,
                },
                None => Stage::Single,
            }
        };
        let scope: Vec<_> = prepared.j.scope.iter().map(String::as_str).collect();
        let full = s.full(&ask.repo);
        let holds = || s.hold_labels.clone();
        let view = seen.0;
        let mut judge = Self::decision_gate(
            s,
            asked,
            view,
            &scope,
            &full,
            &prepared.unit,
            &prepared.j.rows,
            &prepared.j.work,
            &holds,
            &|| false,
            &|| Box::pin(async { Ok(()) }),
        );
        judge.started = if unasked {
            false
        } else {
            match lane.train {
                Some(_) => lane.started.contains(&ask.request),
                None => prepared.j.running || prepared.j.begun || !prepared.j.work.is_empty(),
            }
        };
        let mark = (!unasked).then_some(lane.mark.as_deref()).flatten();
        prepared.j.standing = judge
            .standing(
                self.hub.as_ref(),
                remotes,
                ask,
                &prepared.staged,
                mark,
                stage,
                survey,
            )
            .await;
        let StagedJudge {
            mut j,
            staged,
            unit,
            clean,
            gate,
        } = *prepared;
        if let Err(e) = clean {
            if j.standing.flow.as_ref().is_some_and(|f| f.mark.is_some()) {
                j.standing.proof::<()>(1, Err(e));
            } else {
                j.standing.take::<()>(1, Err(e));
            }
        }
        if !unasked && !j.standing.needs(5) && lane.train.is_some() {
            // An optional gate may have failed after choosing platforms,
            // for example when a unit recipe was missing. Keep that member
            // out of shared tests in either position in the train.
            if gate.is_err() {
                j.targets.clear();
            }
            if j.targets.is_empty() {
                let target = Target {
                    repo: &ask.repo,
                    issue: ask.task(),
                    pr: ask.pr,
                    head: &ask.head,
                    main: &staged.main,
                };
                let originals =
                    complete_originals(&view.events, &view.passed).map_err(anyhow::Error::msg)?;
                let push = crate::tier::bound(target, &originals)?.0.after;
                let cutoff = Asked::cutoff(asked.ok(), push);
                j.after = cutoff.request_after(&originals);
                j.moved = cutoff.timed_bound();
                // A gate-free admission carries no test platforms. Dispatch
                // derives the deployment from the actual first-parent diff.
                j.targets.push(GateUnit {
                    unit,
                    platforms: Vec::new(),
                });
            }
            j.stands = true;
        }
        if let Err(e) = gate
            && j.standing.needs(5)
        {
            j.standing.replace(5, e);
        }
        j.through = view.newest();
        if unasked {
            j.standing.mark_no_ask();
        } else {
            j.staged = Some(staged);
        }
        Ok(j)
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn stage_and_plan<'f>(
        &'f self,
        lane: &'f mut Lane,
        s: &'f Settings,
        ask: &'f LandAsk,
        asked: Result<&'f Asked, &'f str>,
        seen: (&'f View, Option<u64>),
        path_failure: Option<(String, anyhow::Error)>,
        survey: Option<&'f crate::journal::Survey>,
        unasked: bool,
    ) -> futures::future::BoxFuture<'f, Result<StageOutcome>> {
        Box::pin(self.stage_and_plan_inner(
            lane,
            s,
            ask,
            asked,
            seen,
            path_failure,
            survey,
            unasked,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn stage_and_plan_inner(
        &self,
        lane: &mut Lane,
        s: &Settings,
        ask: &LandAsk,
        asked: Result<&Asked, &str>,
        (view, task): (&View, Option<u64>),
        path_failure: Option<(String, anyhow::Error)>,
        survey: Option<&crate::journal::Survey>,
        unasked: bool,
    ) -> Result<StageOutcome> {
        let remotes = lane.remotes.as_ref().context("no Git remotes")?;
        let (ws, forge) = (&remotes.ws, &remotes.forge);
        let main = match survey {
            Some(scan) => Ok(scan.refs.get(MAIN).cloned()),
            None => ws.remote_ref(forge, MAIN).await,
        };
        // What the record alone ends needs nothing of git: the pull ref of a
        // closed change can be gone, and its merge need not stage.
        if let Some(over) = over(ask, view, task) {
            let mut j = Judged {
                main: main.ok().flatten(),
                ..Default::default()
            };
            j.standing.take::<()>(1, Err(over));
            return Ok(StageOutcome::Done(Box::new(j)));
        }
        let main = main?.context("main is absent")?;
        let head = match survey {
            Some(scan) if asked.is_ok() && scan.refs.get(&pull_ref(ask.pr)) == Some(&ask.head) => {
                Some(ask.head.clone())
            }
            // A moved ref can end the request. Confirm it after the receiver answer.
            _ => ws.remote_ref(forge, &pull_ref(ask.pr)).await?,
        };
        let mut j = Judged {
            main: Some(main.clone()),
            ..Default::default()
        };
        if !j.check_head(ask, head.as_deref(), path_failure) {
            return Ok(StageOutcome::Done(Box::new(j)));
        }
        let cached = !unasked
            && lane.train.is_some()
            && lane
                .merges
                .get(&ask.request)
                .is_some_and(|m| m.matches(&main, ask));
        let ends = if cached {
            Ok(())
        } else {
            remotes.fetch_ends(ask.pr, &main, &ask.head).await
        };
        if ends.is_ok() {
            j.fetched = true;
            // Against an older `main` its own landings would count as the change's (#4815).
            let known = lane.known_mains();
            let newer = match remotes.newer_main(&main, &ask.head, &known).await {
                Ok(newer) => newer,
                Err(e) if e.is::<Unmet>() => {
                    j.standing.take::<()>(1, Err(e));
                    return Ok(StageOutcome::Done(Box::new(j)));
                }
                Err(e) => return Err(e),
            };
            if let Some(newer) = newer {
                let why = older_main(&main, &newer);
                j.standing.take::<()>(1, Err(on(1, why)));
                return Ok(StageOutcome::Done(Box::new(j)));
            }
            // Nor is a gate asked for or a merge staged on one that can be older.
            if !lane.mains.whole() {
                j.standing.take::<()>(1, Err(on(1, UNREAD)));
                return Ok(StageOutcome::Done(Box::new(j)));
            }
            if !unasked
                && lane.train.is_none()
                && lane.stack_libs_main.as_deref() != Some(main.as_str())
            {
                let libs = crate::libs::read_users_for_past(ws, &[main.as_str()]).await;
                lane.stack.set_libs(libs);
                lane.stack_libs_main = Some(main.clone());
            }
        }
        let staged = match ends {
            Ok(()) if unasked => remotes.preview_fetched(ask.pr, &main, &ask.head).await,
            Ok(()) if let Some(train) = &lane.train => {
                let cache = lane.merges.get_mut(&ask.request).filter(|_| cached);
                train.stage(ws, &main, ask, cache).await
            }
            Ok(()) => {
                let now = self.now();
                remotes.stage_fetched(ask.pr, &main, &ask.head, now).await
            }
            Err(e) => Err(e),
        };
        let staged = match staged {
            Ok(staged) => staged,
            Err(ref e) if let Some(conflict) = e.downcast_ref::<train::PrefixConflict>() => {
                let enabled = lane.train.as_ref().is_some_and(|t| t.compiling);
                train::ahead::conflict(&mut j, enabled, conflict);
                return Ok(StageOutcome::Done(Box::new(j)));
            }
            Err(e) if e.is::<Unmet>() => {
                j.standing.take::<()>(6, Err(e));
                return Ok(StageOutcome::Done(Box::new(j)));
            }
            Err(e) => return Err(e),
        };
        let stage = if unasked {
            Stage::Unasked {
                merge: &staged.merge,
            }
        } else {
            match &lane.train {
                Some(_) => Stage::Member {
                    base: &main,
                    merge: &staged.merge,
                },
                None => Stage::Single,
            }
        };
        let main = &staged.main;
        // The push brings these commits to `main`, and the forge acts on their
        // closing keywords then.
        let commits = match ws.commit_messages(main, &ask.head).await {
            Ok(commits) => commits,
            Err(e) if e.is::<Unmet>() => {
                j.standing.take::<()>(1, Err(e));
                return Ok(StageOutcome::Done(Box::new(j)));
            }
            Err(e) => return Err(e),
        };
        let closes = closing::check(&s.full(&ask.repo), ask.task(), &commits);
        let clean = if closes.is_ok() {
            hygiene::check(ws, &staged).await?
        } else {
            closes
        };
        if clean.is_err() && !lane.flow_destination {
            j.standing.take(1, clean);
            return Ok(StageOutcome::Done(Box::new(j)));
        }
        if let Some(why) = &view.unproved {
            j.standing.take::<()>(1, Err(on(1, why.as_str())));
            return Ok(StageOutcome::Done(Box::new(j)));
        }
        let target = Target {
            repo: &ask.repo,
            issue: ask.task(),
            pr: ask.pr,
            head: &ask.head,
            main,
        };
        let changes = match remotes.landing_changes(target, &staged.merge, stage).await {
            Ok(paths) => paths,
            Err(e) if e.is::<Unmet>() => {
                j.standing.take::<()>(1, Err(e));
                return Ok(StageOutcome::Done(Box::new(j)));
            }
            Err(e) => return Err(e),
        };
        let paths = changes.combined();
        let mut unplanned = None;
        let chosen = match landing_file(s) {
            Ok(file) => match choose(ws, &ask.repo, &file, &paths, [main, &staged.merge]).await? {
                Err(e) if lane.flow_destination => {
                    unplanned = Some(e);
                    Ok((
                        plan::Chosen {
                            primary: plan::REPOSITORY.to_owned(),
                            is_library: false,
                            lib_users: BTreeSet::new(),
                        },
                        file,
                    ))
                }
                other => other.map(|chosen| (chosen, file)),
            },
            Err(e) => Err(on(5, e.to_string())),
        };
        let Some((chosen, file)) = j.standing.take(1, chosen) else {
            return Ok(StageOutcome::Done(Box::new(j)));
        };
        let unit = chosen.primary.clone();
        j.rows = plan::rows(&file, &ask.repo).clone();
        j.scope = plan::scope_of(&chosen, &j.rows);
        j.is_library = chosen.is_library;
        let gate = if unasked {
            unplanned.map_or(Ok(()), Err)
        } else {
            j.change = Some(Changes {
                unit: unit.clone(),
                paths,
                extra_targets: BTreeSet::new(),
            });
            let source = Source {
                ws,
                file: &file,
                repo: &ask.repo,
                staged: &staged,
                checks: s.checks.as_deref(),
            };
            let targets = if let Some(e) = unplanned {
                Err(e)
            } else if lane.train.is_some() && !plan::whole(&j.rows) {
                source.member_targets(&unit, &changes).await
            } else {
                Box::pin(source.targets(&unit)).await
            };
            if lane.train.is_some() {
                j.member_paths = Some(changes);
            }
            match targets {
                Ok(targets) => {
                    if let Some(change) = &mut j.change {
                        change.extra_targets =
                            targets.iter().skip(1).map(|t| t.unit.clone()).collect();
                    }
                    let target_names: Vec<String> =
                        targets.iter().map(|t| t.unit.clone()).collect();
                    let single_unit = targets.len() == 1 && !j.is_library;
                    j.targets = targets;
                    let own = lane.gates.iter().filter(|row| row.request == ask.request);
                    let own: Vec<_> = own.cloned().collect();
                    let past = Past::for_targets(ws, &staged, target_names, &own);
                    let above = if lane.train.is_some() || !single_unit {
                        Ok(None)
                    } else {
                        self.above(lane, &source, ask, &unit, &own, &mut j).await
                    };
                    match above {
                        Ok(above) => {
                            let on = (&staged, &past, above.as_ref());
                            self.gate(lane, ask, asked, view, on, &mut j).await
                        }
                        Err(e) => Err(e),
                    }
                }
                Err(e) => Err(e),
            }
        };
        Ok(StageOutcome::Ready(Box::new(StagedJudge {
            j,
            staged,
            unit,
            clean,
            gate,
        })))
    }

    /// What the gate of this change stands on, if it depends on asks ahead of it. Its base
    /// is the `main` of now with those merged in the order of landing.
    #[inline(never)]
    pub(super) fn above<'f>(
        &'f self,
        lane: &'f Lane,
        source: &'f Source<'f>,
        ask: &'f LandAsk,
        unit: &'f str,
        own: &'f [AskedOn],
        j: &'f mut Judged,
    ) -> futures::future::BoxFuture<'f, Result<Option<Above>>> {
        Box::pin(self.above_inner(lane, source, ask, unit, own, j))
    }

    async fn above_inner(
        &self,
        lane: &Lane,
        source: &Source<'_>,
        ask: &LandAsk,
        unit: &str,
        own: &[AskedOn],
        j: &mut Judged,
    ) -> Result<Option<Above>> {
        let under = lane.stack.under(unit);
        if under.is_empty() {
            return Ok(None);
        }
        let remotes = lane.remotes.as_ref().context("no Git remotes")?;
        let most = lane.stack.most;
        let names = under.iter().map(|below| format!("#{}", below.pr));
        let names = names.collect::<Vec<_>>().join(", ");
        let why = format!(
            "no build yet: its gate would stand on {} changes ({names}), and \
             figures.stack_ahead is {most}",
            under.len()
        );
        let deep = || Above::Waits {
            why: why.clone(),
            stands: true,
        };
        // A gate from before the figure fell stays.
        let over = under.len() > most;
        if over && !own.iter().any(AskedOn::is_staged) {
            return Ok(Some(deep()));
        }
        let heads: Vec<_> = under.iter().map(|b| (b.pr, b.head.as_str())).collect();
        let (base, tree) = match remotes
            .stack(&source.staged.main, &heads, &ask.head)
            .await?
        {
            Ok(made) => made,
            Err(pr) => {
                return Ok(Some(Above::Waits {
                    why: format!("no build yet: it conflicts with #{pr}, which is to land first"),
                    stands: false,
                }));
            }
        };
        let staged = Staged {
            pr: ask.pr,
            main: base.clone(),
            head: ask.head.clone(),
            merge: tree.clone(),
            tree,
        };
        if over {
            let past = Past::new(&remotes.ws, &staged, unit, own);
            for row in own {
                if row.main != base && !matches!(past.counts(&row.main).await, Ok(Some(_))) {
                    return Ok(Some(deep()));
                }
            }
        }
        let planned = Source {
            staged: &staged,
            ..*source
        };
        let platforms = match Box::pin(planned.targets(unit)).await {
            Ok(mut targets) => {
                ensure!(targets.len() == 1, "a stacked change has one target");
                targets.remove(0).platforms
            }
            // It can be the fault of one ahead.
            Err(e) if e.is::<Unmet>() => {
                return Ok(Some(Above::Waits {
                    why: format!("no build yet on top of {names}: {e}"),
                    stands: false,
                }));
            }
            Err(e) => return Err(e),
        };
        let on = under.iter().map(|below| below.request.clone()).collect();
        j.base = Some((base, on));
        Ok(Some(Above::On(Planned {
            staged,
            platforms,
            names,
            over: over.then_some(why),
        })))
    }
}

/// What an ask changes on this `main`, which is in the workspace.
pub(super) async fn changed(
    remotes: &Remotes,
    s: &Settings,
    ask: &LandAsk,
    main: &str,
) -> Result<Changes> {
    let (ws, name) = (&remotes.ws, pull_ref(ask.pr));
    let head = ws
        .fetch_ref_history(&remotes.forge, &name, "refs/hgl/head")
        .await?;
    ensure!(head.as_ref() == Some(&ask.head), "the head moved");
    let (tree, paths) = remotes.merged_paths(main, &ask.head, Stage::Single).await?;
    let paths = paths.combined();
    let file = landing_file(s)?;
    let chosen = choose(ws, &ask.repo, &file, &paths, [main, &tree]).await??;
    let mut extra_targets = BTreeSet::new();
    if chosen.is_library || !chosen.lib_users.is_empty() {
        let libs = crate::libs::read_users_for_past(ws, &[main, &tree]).await;
        for lib in &chosen.lib_users {
            extra_targets.insert(lib.clone());
            if let Some(users) = libs.get(lib) {
                extra_targets.extend(users.iter().cloned());
            }
        }
        if chosen.is_library
            && let Some(users) = libs.get(&chosen.primary)
        {
            extra_targets.extend(users.iter().cloned());
        }
        extra_targets.remove(&chosen.primary);
    }
    Ok(Changes {
        unit: chosen.primary,
        paths,
        extra_targets,
    })
}

/// The gate of these paths. The outer error is git's, the inner says why
/// there is no gate. `commits` are `main` and the merge.
pub(super) async fn choose(
    ws: &GitWorkspace,
    repo: &str,
    file: &Value,
    paths: &BTreeSet<String>,
    commits: [&str; 2],
) -> Result<Result<plan::Chosen>> {
    let rows = plan::rows(file, repo);
    if plan::whole(rows) {
        let trees = ["units/ in main", "units/ in the merge"];
        for (commit, which) in commits.into_iter().zip(trees) {
            match ws.first_unit_in(commit, which).await {
                Ok(Some(unit)) => return Ok(Err(plan::out_of_date(repo, &unit))),
                Ok(None) => {}
                Err(e) if e.is::<Unmet>() => return Ok(Err(e)),
                Err(e) => return Err(e),
            }
        }
    }
    Ok(plan::choose(repo, rows, paths))
}

/// Why the record so far ends this ask, whatever git and the gate say: the
/// pull request is over, or Forge binds it to another task.
pub(super) fn over(ask: &LandAsk, view: &View, task: Option<u64>) -> Option<anyhow::Error> {
    if let Some(task) = task.filter(|t| *t != ask.task()) {
        return Some(blocked(wrong_task(task)));
    }
    let target = Target {
        repo: &ask.repo,
        issue: ask.task(),
        pr: ask.pr,
        head: &ask.head,
        main: "",
    };
    let originals = complete_originals(&view.events, &view.passed).ok()?;
    let e = crate::tier::from_originals(target, &originals).err()?;
    e.downcast_ref::<Unmet>()
        .is_some_and(Unmet::is_end)
        .then_some(e)
}

/// Whether every place so far was read: the next one is empty, and `tail`, the
/// newest that this run knows of, is not past it.
pub(super) async fn caught_up(
    hub: &dyn Hub,
    history: (Time, u64, Option<Lost>),
    tail: u64,
) -> Check {
    let (made, read, lost) = history;
    if let Err(e) = crate::history::same_evt(hub, made).await {
        let why = redact(&e.to_string());
        return match e.is::<Remade>() {
            true => Check::fail(
                "evidence",
                why,
                "wait: the lander starts again by itself, keeps this evidence and begins anew. \
                 Do not reset or edit it by hand",
            ),
            false => Check::warn(
                "evidence",
                format!("not known whether EVT is still the same: {why}"),
                "see that the hub answers",
            ),
        };
    }
    let through = format!("read through EVT {read}");
    // One set aside in an EVT that is gone is refused, so do not send for it.
    let unskip = match lost.as_ref().is_some_and(|l| !l.ranges.is_empty()) {
        true => "unskip the message if one is set aside there. Else ",
        false => "",
    };
    // A change can land past it, by the rule of `loss.rs`.
    let without = match &lost {
        None => None,
        Some(lost) => match loss::same_seats(hub, lost).await {
            Ok(Ok(())) => Some(format!(
                "{lost} is lost: a change lands only if each turn that could write it began later"
            )),
            Ok(Err(why)) => {
                return Check::fail(
                    "evidence",
                    format!("{through}. {lost} is lost, and {why}: nothing lands"),
                    format!("{unskip}ask the architect"),
                );
            }
            Err(e) => Some(format!(
                "{lost} is lost, and it is not known whether anything lands: {}",
                redact(&e.to_string())
            )),
        },
    };
    let next = hub.read_at(&Place::new(hub::EVENTS, read + 1)).await;
    let behind = match next {
        Err(e) => Some(format!("{through}, the next place is unread: {e}")),
        Ok(Some(_)) => Some(format!("{through}, EVT {} waits", read + 1)),
        Ok(None) if tail == 0 => Some(format!("{through}, not known to be the newest")),
        Ok(None) if read < tail => Some(format!("{through} of at least {tail}")),
        Ok(None) => None,
    };
    match (behind, without) {
        (None, None) => Check::ok("evidence", format!("{through}, the newest place")),
        (behind, Some(without)) => {
            let line = behind.unwrap_or_else(|| format!("{through}, the newest place"));
            Check::warn(
                "evidence",
                redact(&format!("{line}. {without}")),
                format!("{unskip}a change from before that needs a new task and pull request"),
            )
        }
        (Some(line), None) => Check::warn(
            "evidence",
            redact(&line),
            "wait for it to catch up. If the place stays, see the health of its message",
        ),
    }
}
