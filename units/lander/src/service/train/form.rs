use super::*;
use crate::standing::fails;

/// The receiver's answer, the history and the judgement of one member.
type Looked = (Result<Asked, String>, View, Judged);

/// Read-only snapshot inputs for [Lander::evaluate_members].
struct EvalCtx<'f, 'a> {
    r: &'f Repo,
    s: &'f Settings,
    ordered: &'f [&'a (LandAsk, (usize, usize))],
    refused_visits: &'f BTreeSet<u64>,
    order: &'f [Admission],
    active: &'f Option<TrainGate>,
    pinned: &'f BTreeSet<&'f String>,
    waiting: &'f BTreeMap<&'f String, &'f Admission>,
    build_ids: &'f BTreeSet<String>,
    saved_positions: &'f [Admission],
    lease: &'f str,
    pinned_first: bool,
    full_flow: bool,
    later: bool,
    cfg: Option<crate::settings::CompileAhead>,
    limits: (usize, u32),
}

/// Mutable state built across [Lander::evaluate_members].
struct EvalState<'f, 'a> {
    lane: &'f mut Lane,
    queued: &'f mut Vec<&'a LandAsk>,
    removed: &'f mut BTreeSet<String>,
    deferred: &'f mut BTreeSet<&'a str>,
    ready: &'f mut Vec<Admission>,
    statuses: &'f mut Vec<(&'a LandAsk, (usize, usize), Judged)>,
    plans: &'f mut Vec<Tip>,
    candidates: &'f mut Vec<Candidate<'a>>,
    following: &'f mut Vec<Candidate<'a>>,
    compiled_events: &'f mut BTreeMap<String, Message>,
    successor: &'f mut Train,
    unchanged: &'f mut bool,
    solo: &'f mut Option<solo::Solo<'a>>,
    survey: &'f mut crate::journal::Survey,
    path_failures: &'f mut review::PathFailures,
    reviews: &'f mut crate::journal::ReviewWait,
}

enum ReconcileOutcome {
    Return,
    Ready(Box<Reconciled>),
}

struct Reconciled {
    gate: Option<TrainGate>,
    without_gate: Option<TrainGate>,
    answers: plan::Asked,
    successor_len: usize,
    listed: recheck::Listed,
}

struct Committed {
    revised: Vec<LandAsk>,
    answers: plan::Asked,
    jobs: TrainJobs,
    spent: (usize, bool),
    reviews: crate::journal::ReviewWait,
    kept_progress: Option<Progress>,
    review: review::Check,
    waits: BTreeMap<u64, u32>,
    dispatch_free: bool,
    failed_compile: Option<(usize, plan::TrainFailure, Vec<crate::ahead::Position>)>,
}

enum ResolveOutcome {
    Return,
    Publish(Option<anyhow::Error>),
}

impl Lander {
    /// A look with the reads that the members share. The future is made here, out of the
    /// deep stack of the forming.
    #[inline(never)]
    pub(in super::super) fn previewed<'f>(
        &'f self,
        lane: &'f mut Lane,
        s: &'f Settings,
        ask: &'f LandAsk,
        path_failure: Option<(String, anyhow::Error)>,
        survey: &'f crate::journal::Survey,
    ) -> futures::future::BoxFuture<'f, Result<Looked>> {
        let work = self.look(lane, s, ask, path_failure, Some(survey));
        Box::pin(crate::git::preview(work))
    }

    /// The future is large. It is made here, not in the frame of the round.
    #[inline(never)]
    pub(in super::super) fn form_train<'f>(
        &'f self,
        lane: &'f mut Lane,
        r: &'f Repo,
        s: &'f Settings,
        asks: &'f [(LandAsk, (usize, usize))],
        refused_visits: &'f BTreeSet<u64>,
        formation: Formation<'f>,
    ) -> futures::future::BoxFuture<'f, Result<()>> {
        Box::pin(self.formed(lane, r, s, asks, refused_visits, formation))
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn finish_ask<'f>(
        &'f self,
        lane: &'f mut Lane,
        r: &'f Repo,
        s: &'f Settings,
        ask: &'f LandAsk,
        view: &'f mut View,
        judged: &'f Judged,
        end: End,
        why: &'f str,
        reviews: &'f mut crate::journal::ReviewWait,
        removed: &'f mut BTreeSet<String>,
    ) -> futures::future::BoxFuture<'f, Result<bool>> {
        Box::pin(self.finish_ask_inner(lane, r, s, ask, view, judged, end, why, reviews, removed))
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_ask_inner(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        ask: &LandAsk,
        view: &mut View,
        judged: &Judged,
        end: End,
        why: &str,
        reviews: &mut crate::journal::ReviewWait,
        removed: &mut BTreeSet<String>,
    ) -> Result<bool> {
        if !self.fresh_decision(lane, ask, view, judged).await? {
            return Ok(false);
        }
        if let Some(batch) = lane.train.as_ref().expect("preview").live {
            self.check_train_enabled(&lane.repo, batch)?;
        }
        if !self.terminal(r, s, ask, judged, end, why).await? {
            return Ok(false);
        }
        removed.insert(ask.request.clone());
        reviews.retain(|id| id != ask.request);
        Ok(true)
    }

    async fn formed(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        asks: &[(LandAsk, (usize, usize))],
        refused_visits: &BTreeSet<u64>,
        formation: Formation<'_>,
    ) -> Result<()> {
        let compile_ahead = s.compile_ahead.get(&lane.repo);
        let (
            lease,
            order,
            active,
            jobs,
            answers,
            recheck,
            mut reviews,
            build_ids,
            saved_positions,
            stopped,
        ) = {
            let mut slot = r.slot.lock().await;
            let journal = self.journal(&mut slot, &lane.repo, &s.figures).await?;
            (
                journal.lease_token().to_owned(),
                journal.train().to_vec(),
                journal.train_gate().cloned(),
                journal.train_jobs().clone(),
                journal.train_answers().clone(),
                journal.train_wait().cloned(),
                journal.review_wait().clone(),
                journal
                    .ahead()
                    .rows
                    .iter()
                    .flat_map(|p| p.jobs.iter().map(|j| j.build().to_owned()))
                    .collect::<BTreeSet<_>>(),
                journal
                    .ahead()
                    .rows
                    .iter()
                    .take_while(|p| !p.jobs.is_empty())
                    .map(|p| p.member.clone())
                    .collect::<Vec<_>>(),
                journal.ahead().stop(compile_ahead).is_some(),
            )
        };
        let pinned_first = if let Formation::Pinned(first) = formation {
            ensure!(active.as_ref() == Some(first), "train gate changed");
            true
        } else {
            false
        };
        let cfg = compile_ahead.copied().filter(|_| {
            !stopped
                && jobs.is_empty()
                && active.as_ref().is_none_or(|g| g.search.is_none())
                && lane.train.as_ref().is_some_and(|t| t.live.is_some())
        });
        lane.train.as_mut().expect("train").compiling = cfg.is_some();
        let mut compiled_events = BTreeMap::new();
        let mut following: Vec<Candidate<'_>> = Vec::new();
        // Flow destinations must check the entire queue for ancestors before
        // dispatch. That full pass already has the successor's visits.
        let full_flow = lane.flow_destination && matches!(formation, Formation::All);
        let later = matches!(formation, Formation::Later);
        let mut unchanged = true;
        let mut successor = Train::default();
        let mut plans = Vec::new();
        let mut candidates: Vec<Candidate<'_>> = Vec::new();
        let pinned = active
            .iter()
            .flat_map(|g| g.members.iter())
            .map(|m| &m.request)
            .collect::<BTreeSet<_>>();
        lane.started = pinned.iter().map(|id| (*id).clone()).collect();
        // Preserve first admission through restarts. Queue order breaks
        // ties between changes first found ready in this look.
        let places: BTreeMap<_, _> = active
            .iter()
            .flat_map(|g| g.members.iter())
            .chain(order.iter().filter(|m| !pinned.contains(&m.request)))
            .map(|m| &m.request)
            .zip(0..)
            .collect();
        let mut ordered: Vec<_> = asks.iter().collect();
        ordered.sort_by_key(|(ask, _)| places.get(&ask.request).copied().unwrap_or(usize::MAX));
        reviews.retain(|id| asks.iter().any(|(a, _)| a.request == id));
        let mut queued: Vec<_> = ordered.iter().map(|(ask, _)| ask).collect();
        let mut path_failures = if reviews.excluded.is_empty() {
            lane.review_ancestry.clear();
            BTreeMap::new()
        } else {
            self.extend_reviews(lane, r, s, &order, &mut reviews, &queued)
                .await?
        };
        let mut removed = BTreeSet::new();
        let mut deferred = BTreeSet::new();
        let mut ready = Vec::new();
        let mut statuses = Vec::new();
        let limits = s.recipe_limits(&lane.repo);
        let mut solo: Option<solo::Solo<'_>> = None;
        let waiting: BTreeMap<_, _> = order
            .iter()
            .filter(|m| m.recipe_wait.is_some())
            .map(|m| (&m.request, m))
            .collect();
        let selected =
            |(a, _): &(LandAsk, (usize, usize))| !pinned_first || pinned.contains(&a.request);
        let pulls = ordered
            .iter()
            .copied()
            .filter(|row| selected(row))
            .map(|(a, _)| a.pr);
        let mut survey = crate::journal::Survey::start(self, lane, pulls).await?;
        let evidence = ordered
            .iter()
            .copied()
            .filter(|row| selected(row))
            .filter(|(a, _)| {
                !lane.main_wait.contains_key(&a.request) && !refused_visits.contains(&a.pr)
            })
            .map(|(a, _)| (a.pr, a.task(), risk::Issues::new()));
        survey.select(self, &lane.repo, evidence).await?;

        let done = self
            .evaluate_members(
                EvalCtx {
                    r,
                    s,
                    ordered: &ordered,
                    refused_visits,
                    order: &order,
                    active: &active,
                    pinned: &pinned,
                    waiting: &waiting,
                    build_ids: &build_ids,
                    saved_positions: &saved_positions,
                    lease: &lease,
                    pinned_first,
                    full_flow,
                    later,
                    cfg,
                    limits,
                },
                EvalState {
                    lane,
                    queued: &mut queued,
                    removed: &mut removed,
                    deferred: &mut deferred,
                    ready: &mut ready,
                    statuses: &mut statuses,
                    plans: &mut plans,
                    candidates: &mut candidates,
                    following: &mut following,
                    compiled_events: &mut compiled_events,
                    successor: &mut successor,
                    unchanged: &mut unchanged,
                    solo: &mut solo,
                    survey: &mut survey,
                    path_failures: &mut path_failures,
                    reviews: &mut reviews,
                },
            )
            .await?;
        if done {
            return Ok(());
        }

        // A pinned member leaving changes the gate itself. Revisit the
        // deferred suffix with a fresh snapshot after checking all pins.
        if pinned_first && !removed.is_empty() {
            lane.train.as_mut().expect("preview").again = true;
            return Ok(());
        }
        let mut survivors;
        let asks = if removed.is_empty() {
            asks
        } else {
            survivors = asks.to_vec();
            settle::compact(&mut survivors, &removed);
            let positions: BTreeMap<_, _> =
                survivors.iter().map(|(a, p)| (&a.request, *p)).collect();
            for (ask, place, _) in &mut statuses {
                *place = positions[&ask.request];
            }
            survivors.as_slice()
        };
        let train = lane.train.as_mut().expect("preview");
        let parked =
            solo.and_then(|edit| edit.select(train, &mut ready, &mut plans, &mut candidates));
        let Reconciled {
            mut gate,
            without_gate,
            answers,
            successor_len,
            listed,
        } = match self
            .reconcile_gate(
                lane,
                r,
                s,
                asks,
                refused_visits,
                &active,
                &pinned,
                &order,
                &queued,
                &jobs,
                answers,
                cfg,
                later,
                &mut ready,
                &mut plans,
                &mut candidates,
                &mut following,
                &mut statuses,
                &mut reviews,
            )
            .await?
        {
            ReconcileOutcome::Return => return Ok(()),
            ReconcileOutcome::Ready(reconciled) => *reconciled,
        };
        let committed = self
            .commit_and_ahead(
                lane,
                r,
                s,
                asks,
                &lease,
                &order,
                &active,
                &jobs,
                &answers,
                &recheck,
                &removed,
                &places,
                &deferred,
                &waiting,
                &compiled_events,
                &listed,
                cfg,
                limits,
                pinned_first,
                full_flow,
                later,
                successor_len,
                parked,
                &mut gate,
                &without_gate,
                ready,
                &plans,
                &candidates,
                &statuses,
                reviews,
            )
            .await?;
        let Committed {
            revised: committed_asks,
            answers,
            jobs,
            spent,
            mut reviews,
            kept_progress,
            mut review,
            waits,
            dispatch_free,
            failed_compile,
        } = *committed;
        let revised = committed_asks;
        for c in &mut candidates {
            c.ask = revised
                .iter()
                .find(|a| a.request == c.ask.request)
                .context("train member left")?;
        }
        if let Some((index, failure, prefix)) = failed_compile {
            return self
                .refuse_failed_compile(
                    lane, r, s, &lease, &gate, &revised, candidates, following, index, failure,
                    prefix,
                )
                .await;
        }
        let failed = match self
            .resolve_gate(
                lane,
                r,
                s,
                gate,
                without_gate,
                dispatch_free,
                later,
                &mut plans,
                &candidates,
                &mut statuses,
                (&jobs, &answers, spent),
                kept_progress,
                &mut reviews,
                &mut review,
            )
            .await?
        {
            ResolveOutcome::Return => return Ok(()),
            ResolveOutcome::Publish(failed) => failed,
        };
        self.publish_statuses(
            lane,
            r,
            s,
            asks,
            &candidates,
            statuses,
            &waits,
            limits,
            &survey,
            failed.as_ref(),
        )
        .await?;
        failed.map_or(Ok(()), Err)
    }

    #[inline(never)]
    fn evaluate_members<'f, 'a: 'f>(
        &'f self,
        ctx: EvalCtx<'f, 'a>,
        state: EvalState<'f, 'a>,
    ) -> futures::future::BoxFuture<'f, Result<bool>> {
        Box::pin(self.evaluate_members_inner(ctx, state))
    }

    async fn evaluate_members_inner<'a>(
        &self,
        ctx: EvalCtx<'_, 'a>,
        state: EvalState<'_, 'a>,
    ) -> Result<bool> {
        let EvalCtx {
            r,
            s,
            ordered,
            refused_visits,
            order,
            active,
            pinned,
            waiting,
            build_ids,
            saved_positions,
            lease,
            pinned_first,
            full_flow,
            later,
            cfg,
            limits,
        } = ctx;
        let EvalState {
            lane,
            queued,
            removed,
            deferred,
            ready,
            statuses,
            plans,
            candidates,
            following,
            compiled_events,
            successor,
            unchanged,
            solo,
            survey,
            path_failures,
            reviews,
        } = state;
        let selected =
            |(a, _): &(LandAsk, (usize, usize))| !pinned_first || pinned.contains(&a.request);
        let width = s.figures.train_reads as usize;
        for (index, &entry) in ordered.iter().enumerate() {
            let (ask, place) = entry;
            // Give the pinned gate its landing decision before judging another train.
            if pinned_first && !pinned.contains(&ask.request) {
                deferred.insert(ask.request.as_str());
                continue;
            }
            self.keep_lease(&lane.repo, r, s).await?;
            if !survey.answers.contains_key(&ask.pr)
                && !lane.main_wait.contains_key(&ask.request)
                && !refused_visits.contains(&ask.pr)
            {
                let group = ordered[index..]
                    .iter()
                    .copied()
                    .take(width)
                    .filter(|row| selected(row))
                    .filter(|(a, _)| {
                        !lane.main_wait.contains_key(&a.request) && !refused_visits.contains(&a.pr)
                    })
                    .map(|(a, _)| (a.pr, a.task()));
                survey.read(self, lane, s, group).await?;
                self.same_evt().await?;
            }
            if let Some((main, through, why)) = lane.main_wait.get(&ask.request) {
                let mut judged = Judged {
                    batch: Some(lane.batch),
                    through: *through,
                    main: Some(main.clone()),
                    ..Default::default()
                };
                judged.standing.word = lane.words.get(&ask.request).cloned();
                judged.standing.take::<()>(1, Err(on(1, why)));
                statuses.push((ask, *place, judged));
                continue;
            }
            if refused_visits.contains(&ask.pr) {
                self.hold_train(
                    lane,
                    r,
                    s,
                    std::slice::from_ref(entry),
                    "receiver refused this pull request",
                )
                .await?;
                continue;
            }
            let saved_wait = waiting.get(&ask.request).copied();
            // A parked edit was judged on published main. Keep it out of
            // the pinned prefix and out of the parents of later admissions.
            let prefix = (active.is_some() && saved_wait.is_some())
                .then(|| lane.train.replace(Train::default()));
            let looked = self
                .previewed(lane, s, ask, path_failures.remove(&ask.request), survey)
                .await;
            if let Some(prefix) = prefix {
                lane.train = prefix;
            }
            let (asked, mut view, mut judged) = looked?;
            // A group that needs a gate goes without one that may start none, also where that
            // one needs no tests itself. What depends on it stays out by the rule below.
            let fresh = active.is_none() || pinned.contains(&ask.request);
            if fresh
                && !judged.standing.needs(5)
                && !lane.started.contains(&ask.request)
                && !judged.omits_gate(candidates)
                && let Some(why) = judged.standing.waits.take()
            {
                judged.standing.replace(7, fails(7, why));
            }
            // An earlier descendant can already contain this head. Staging
            // then stopped before the flow was known. Judge on published
            // main for exclusions, never to append that merge to the prefix.
            let check_conflict = lane.flow_destination && judged.prefix_conflict;
            let mut on_main = None;
            if check_conflict
                || (judged.standing.end().is_some()
                    && !ready.is_empty()
                    && !(cfg.is_some() && judged.prefix_conflict))
            {
                let prefix = lane.train.replace(Train::default());
                let standalone = self.previewed(lane, s, ask, None, survey).await;
                lane.train = prefix;
                let (_, fresh, alone) = standalone?;
                ensure!(alone.main == judged.main, "train base changed");
                if check_conflict {
                    on_main = Some(alone.standing);
                } else if alone.standing.end().is_some() {
                    view = fresh;
                    judged = alone;
                } else {
                    let mut alone = alone;
                    alone
                        .standing
                        .replace(9, on(9, "waiting for the preceding train"));
                    statuses.push((ask, *place, alone));
                    continue;
                }
            }
            if let Some((end, why)) = judged.standing.end() {
                ensure!(!lane.unread, "incomplete train history");
                let body = self.status_now(ask, &mut judged, *place).await?;
                self.tell(lane, r, s, ask, body).await?;
                if self
                    .finish_ask(
                        lane, r, s, ask, &mut view, &judged, end, &why, reviews, removed,
                    )
                    .await?
                {
                    queued.retain(|a| a.request != ask.request);
                    continue;
                }
                lane.train.as_mut().expect("preview").again = true;
                return Ok(true);
            }
            ensure!(!lane.unread, "train waits for the remaining merge events");
            // Without the row (for example while Forge risk is missing),
            // needs(5) is a default, not evidence that a gate will protect
            // this head. Keep its dependants out in either queue order.
            let root = on_main.as_ref().unwrap_or(&judged.standing);
            let waiting = root.blocks_dependants(lane.flow_destination);
            let flow = judged.standing.flow.as_ref().filter(|f| f.mark.is_some());
            // A test waiver may have ended while this request was held.
            // Its own gate can now run even if a join-only proof is absent.
            let alone = flow.is_some()
                && !judged.standing.can_join()
                && ready.is_empty()
                && (judged.standing.holds() || judged.standing.only_gate_open());
            // A temporary hold ends as soon as ordinary admission is
            // possible. Only a timed-out green gate must await its review.
            let may_join = judged.standing.can_join()
                && (reviews.before_gate.contains(&ask.request)
                    || judged.standing.review_wait().is_none());
            reviews.reconsider(
                &ask.request,
                root.risk_complete,
                !waiting && (alone || may_join),
            );
            // No gate starts a review timer here. Exclude a waiting root
            // immediately, together with every ask that could carry it.
            if waiting && reviews.hold_before_gate(&ask.request) {
                *path_failures = self
                    .extend_reviews(lane, r, s, order, reviews, queued)
                    .await?;
                // Admission order can differ from ancestry. Re-form before
                // sending any work if the closure reaches an earlier member.
                if ready
                    .iter()
                    .any(|m: &Admission| reviews.excluded.contains_key(&m.request))
                {
                    let mut slot = r.slot.lock().await;
                    let journal = self.journal(&mut slot, &lane.repo, &s.figures).await?;
                    ensure!(
                        journal.lease_token() == lease
                            && journal.train() == order
                            && journal.train_gate() == active.as_ref(),
                        "train changed during exclusion"
                    );
                    journal
                        .save_train(order.to_vec(), active.clone(), reviews.clone())
                        .await?;
                    lane.train.as_mut().expect("preview").again = true;
                    return Ok(true);
                }
            }
            if reviews.excluded.contains_key(&ask.request) {
                let why = if let Some(reason) = reviews.risk_reason(&ask.request) {
                    reason
                } else if lane.flow_destination {
                    review::PREDECESSOR
                } else {
                    "waiting for review after the green train timed out"
                };
                judged.standing.replace(9, on(9, why));
                statuses.push((ask, *place, judged));
                continue;
            }
            let eligible = judged.stands && (judged.standing.join_gate() || alone);
            if !build_ids.is_empty() && cfg.is_some() && eligible {
                for event in
                    complete_originals(&view.events, &view.passed).map_err(anyhow::Error::msg)?
                {
                    if event.env.kind == "evt.builder.built"
                        && event.env.v == 3
                        && event
                            .env
                            .about
                            .as_ref()
                            .is_some_and(|a| a.pr == Some(ask.pr))
                        && let Some(id) = event.body["id"].as_str()
                        && build_ids.contains(id)
                    {
                        compiled_events.insert(id.to_owned(), event.clone());
                    }
                }
            }
            if let Some(parked) = solo
                && !crate::git::preview(parked.can_pass(
                    &lane.remotes.as_ref().context("no Git remotes")?.ws,
                    &lane.gates,
                    ask,
                    judged.change.as_ref(),
                    eligible,
                ))
                .await?
            {
                let why = if judged
                    .change
                    .as_ref()
                    .is_some_and(|c| crate::builds::changes_recipe(&c.paths))
                {
                    "root recipe changes need separate gates"
                } else {
                    "waiting for a predecessor behind the root recipe change"
                };
                judged.standing.replace(9, on(9, why));
                statuses.push((ask, *place, judged));
                continue;
            }
            if eligible {
                let answered = asked.map_err(anyhow::Error::msg)?;
                let visit = answered.visit.clone();
                let waited = saved_wait
                    .filter(|m| m.visit == visit && m.staged.head == ask.head)
                    .and_then(|m| m.recipe_wait);
                let units = !plan::whole(&judged.rows);
                let plan_only = lane.train.as_ref().expect("preview").plan_only;
                // Also on a later main.
                if judged.standing.needs(5)
                    && !plan_only
                    && let Some(why) = self.set_aside_before(ask, &visit, &view).await?
                {
                    if self
                        .finish_ask(
                            lane,
                            r,
                            s,
                            ask,
                            &mut view,
                            &judged,
                            isolate::FAILED,
                            &why,
                            reviews,
                            removed,
                        )
                        .await?
                    {
                        queued.retain(|a| a.request != ask.request);
                        continue;
                    }
                    lane.train.as_mut().expect("preview").again = true;
                    return Ok(true);
                }
                let train = lane.train.as_mut().expect("preview");
                if active.is_some() && waited.is_some() {
                    let mut member = saved_wait.expect("saved wait").clone();
                    member.staged = judged.staged.take().context("missing train merge")?;
                    ready.push(member);
                    statuses.push((ask, *place, judged));
                    continue;
                }
                if let Some(first) = candidates.first() {
                    ensure!(first.rows == judged.rows, "train gate settings changed");
                }
                // Such a one lands first, without a gate, and the tests of this one come after.
                let untested = !judged.omits_gate(candidates)
                    && statuses
                        .iter()
                        .any(|(of, _, judged): &(&LandAsk, _, Judged)| {
                            judged.standing.waits.is_some()
                                && !lane.started.contains(&of.request)
                                && candidates.iter().any(|c| c.ask.request == of.request)
                        });
                let saved = active.as_ref().map(|_| pinned.contains(&ask.request));
                let limit = ((lane.batch.fits(saved, candidates.len())
                    && (saved.is_some() || cfg.is_none_or(|c| candidates.len() < c.length)))
                    || (saved.is_none() && !units && train.live.is_none()))
                    && candidates.first().is_none_or(|c| !c.alone)
                    && !untested;
                if train.include(units, ready.len(), candidates.len(), limit)? {
                    let remote = lane.remotes.as_ref().context("no Git remotes")?;
                    let skip = judged.omits_gate(candidates);
                    let plan = train
                        .next_tip(&remote.ws, &judged, ask, candidates, plans)
                        .await;
                    match plan {
                        Ok(None) => judged
                            .standing
                            .replace(9, on(9, "waiting for a separate landing before testing")),
                        Ok(Some(next)) => {
                            lane.passed_over.remove(&ask.request);
                            let candidate =
                                Candidate::new(ask, answered, view, &judged, alone, flow);
                            let member = train.admit(ask, visit, &mut judged)?;
                            if !skip
                                && active.is_none()
                                && solo.is_none()
                                && ready.is_empty()
                                && queued.len() > limits.0
                                && waited.unwrap_or(0) < limits.1
                                && crate::builds::changes_recipe(&train.paths[0])
                            {
                                *solo = Some(solo::Solo::hold(
                                    train,
                                    member,
                                    next,
                                    candidate,
                                    waited.unwrap_or(0),
                                    limits,
                                ));
                            } else {
                                plans.push(next);
                                candidates.push(candidate);
                                ready.push(member);
                            }
                        }
                        // Close the prefix at a trigger or recipe boundary. Keep
                        // this admission and every later one for the next gate.
                        Err(e) if units && e.is::<Unmet>() && !plans.is_empty() => {
                            ready.push(train.admit(ask, visit, &mut judged)?);
                        }
                        Err(e) if e.is::<Unmet>() => {
                            // The next look finds it behind the gate of the others.
                            lane.passed_over.insert(ask.request.clone(), e.to_string());
                            judged.standing.replace(5, e);
                        }
                        Err(e) => return Err(e),
                    }
                } else {
                    *unchanged &= saved_positions.get(ready.len()).is_some_and(|p| {
                        p.request == ask.request
                            && p.visit == visit
                            && Some(&p.staged) == judged.staged.as_ref()
                            && (!units || p.targets == judged.targets)
                    });
                    if (full_flow || later)
                        && let Some(c) = cfg
                        && !candidates.is_empty()
                        && judged.standing.waits.is_none()
                        && !judged.targets[0].platforms.is_empty()
                        && ready.len() == candidates.len() + successor.paths.len()
                        && (*unchanged || successor.paths.len() < c.length.min(lane.batch.limit()))
                    {
                        let ws = &lane.remotes.as_ref().context("no Git remotes")?.ws;
                        let published = judged
                            .main
                            .replace(ready[candidates.len() - 1].staged.merge.clone());
                        let previous_root = following.iter().any(|c| c.unit == plan::REPOSITORY);
                        let next = successor.next_plan(ws, &judged, ask, previous_root).await;
                        judged.main = published;
                        match next {
                            Ok(tip) if tip.platforms == plans[0].platforms => {
                                lane.passed_over.remove(&ask.request);
                                following.push(Candidate::new(
                                    ask, answered, view, &judged, alone, flow,
                                ));
                                successor.paths.push(
                                    judged
                                        .change
                                        .as_ref()
                                        .context("missing successor paths")?
                                        .paths
                                        .clone(),
                                );
                                successor
                                    .member_paths
                                    .extend(judged.member_paths.iter().cloned());
                            }
                            Ok(_) => (),
                            // The next gate will go without it, as this look sees it.
                            Err(e) if e.is::<Unmet>() && !units => {
                                lane.passed_over.insert(ask.request.clone(), e.to_string());
                            }
                            Err(e) if e.is::<Unmet>() || !judged.standing.needs(5) => (),
                            Err(e) => return Err(e),
                        }
                    }
                    ready.push(train.admit(ask, visit, &mut judged)?);
                }
            } else if let Some(member) = &judged.staged
                && Some(&member.main) != judged.main.as_ref()
                && let Some(reason) = judged.standing.review_wait()
            {
                // Only a real gap on published main should solicit a review.
                // Line 9 explains why it could not join this prefix.
                let wait = format!("waiting to join the train on {}: {reason}", member.main);
                let prefix = lane.train.replace(Train::default());
                let standalone = self.previewed(lane, s, ask, None, survey).await;
                lane.train = prefix;
                let (_, _, mut alone) = standalone?;
                ensure!(
                    !lane.unread && alone.main == judged.main,
                    "train base changed"
                );
                alone.standing.replace(9, on(9, wait));
                judged = alone;
            }
            judged.standing.word = lane.words.get(&ask.request).cloned();
            statuses.push((ask, *place, judged));
        }
        Ok(false)
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn reconcile_gate<'f, 'a: 'f>(
        &'f self,
        lane: &'f mut Lane,
        r: &'f Repo,
        s: &'f Settings,
        asks: &'f [(LandAsk, (usize, usize))],
        refused_visits: &'f BTreeSet<u64>,
        active: &'f Option<TrainGate>,
        pinned: &'f BTreeSet<&'f String>,
        order: &'f [Admission],
        queued: &'f [&'a LandAsk],
        jobs: &'f TrainJobs,
        answers: plan::Asked,
        cfg: Option<crate::settings::CompileAhead>,
        later: bool,
        ready: &'f mut Vec<Admission>,
        plans: &'f mut Vec<Tip>,
        candidates: &'f mut Vec<Candidate<'a>>,
        following: &'f mut Vec<Candidate<'a>>,
        statuses: &'f mut Vec<(&'a LandAsk, (usize, usize), Judged)>,
        reviews: &'f mut crate::journal::ReviewWait,
    ) -> futures::future::BoxFuture<'f, Result<ReconcileOutcome>> {
        Box::pin(self.reconcile_gate_inner(
            lane,
            r,
            s,
            asks,
            refused_visits,
            active,
            pinned,
            order,
            queued,
            jobs,
            answers,
            cfg,
            later,
            ready,
            plans,
            candidates,
            following,
            statuses,
            reviews,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn reconcile_gate_inner<'a>(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        asks: &[(LandAsk, (usize, usize))],
        refused_visits: &BTreeSet<u64>,
        active: &Option<TrainGate>,
        pinned: &BTreeSet<&String>,
        order: &[Admission],
        queued: &[&'a LandAsk],
        jobs: &TrainJobs,
        mut answers: plan::Asked,
        cfg: Option<crate::settings::CompileAhead>,
        later: bool,
        ready: &mut Vec<Admission>,
        plans: &mut Vec<Tip>,
        candidates: &mut Vec<Candidate<'a>>,
        following: &mut Vec<Candidate<'a>>,
        statuses: &mut Vec<(&'a LandAsk, (usize, usize), Judged)>,
        reviews: &mut crate::journal::ReviewWait,
    ) -> Result<ReconcileOutcome> {
        let train = lane.train.as_mut().expect("preview");
        // Read once: what lets members stay below is what keeps or ends the search.
        let current = match active.as_ref().and_then(|old| old.search.as_ref()) {
            Some(search) => search.current(self.hub.as_ref()).await?,
            None => true,
        };
        let gone: BTreeSet<_> = active
            .iter()
            .flat_map(|old| &old.members)
            .filter(|m| {
                refused_visits.contains(&m.staged.pr)
                    || !asks.iter().any(|(ask, _)| ask.request == m.request)
                    || lane.visits.as_ref().is_some_and(|v| {
                        v.began(m.staged.pr).is_some() && !v.same_visit(m.staged.pr, &m.visit)
                    })
            })
            .map(|m| &m.request)
            .collect();
        // A search is for its members. One that is known to be out ends it at once, also where
        // the ask stays, as under a hold. One that only waits can be back at the next look.
        let left = |statuses: &[(&LandAsk, (usize, usize), Judged)], group: &[Candidate<'_>]| {
            active.as_ref().is_some_and(|old| {
                let kept_out = |m: &Admission| {
                    statuses.iter().any(|(ask, _, judged)| {
                        ask.request == m.request && judged.standing.is_kept_out()
                    }) && !group.iter().any(|c| c.ask.request == m.request)
                };
                let mut members = old.members.iter();
                old.search.is_some() && members.any(|m| gone.contains(&m.request) || kept_out(m))
            })
        };
        // News of a label comes before the forge has read it. What has passed is not given up
        // for that, and nothing lands on it: an unread member is out of this look.
        let unread = active.as_ref().filter(|old| {
            statuses.iter().any(|(ask, _, judged)| {
                judged.standing.unread
                    && judged.main.as_ref() == Some(&old.members[0].staged.main)
                    && pinned.contains(&ask.request)
            })
        });
        let rereads = !train.plan_only
            && gone.is_empty()
            && !left(statuses, candidates)
            && unread.is_some_and(|old| {
                let over =
                    |(of, until): &(String, Time)| *of == old.tip().merge && self.now() >= *until;
                !lane.rereads.as_ref().is_some_and(over)
            });
        // The look can have taken minutes, so a group that is not saved yet is read again.
        // Nothing is saved while the gate of now stays for the forge.
        let unsaved = !rereads
            && !train.plan_only
            && !candidates.is_empty()
            && active.as_ref().is_none_or(|g| {
                !current
                    || g.members[..] != ready[..candidates.len()]
                    || plans.last().is_none_or(|p| p.platforms != g.platforms)
            });
        let mut listed = recheck::Listed::of(s);
        if unsaved {
            // No member counts as started that is judged again for it.
            lane.started.clear();
            let grouped: Vec<_> = candidates.iter().map(|c| &c.ask.request).collect();
            let group = recheck::Group {
                ready,
                plans,
                candidates,
                statuses,
                reviews,
                order,
                queued,
                listed: &mut listed,
            };
            if let Some(news) = self.recheck_group(lane, r, s, group).await? {
                // These were planned on a tip that is gone.
                following.clear();
                // A gate that none of its members may go on with ends below.
                if candidates.is_empty() && active.is_none() {
                    // The next look can say less: why each one left is told here.
                    for (ask, place, judged) in statuses.iter_mut() {
                        if grouped.contains(&&ask.request) {
                            let body = self.status_now(ask, judged, *place).await?;
                            self.tell(lane, r, s, ask, body).await?;
                        }
                    }
                    // Where the intake is behind that news, it wakes the lane once it has it.
                    // A look before that would find the same group.
                    lane.train.as_mut().expect("preview").again =
                        self.evidence.read().through() >= news;
                    return Ok(ReconcileOutcome::Return);
                }
            }
        }
        let train = lane.train.as_mut().expect("preview");
        let mut gate = plans.last().map(|plan| TrainGate {
            members: ready.iter().take(candidates.len()).cloned().collect(),
            platforms: plan.platforms.clone(),
            search: None,
            restart: None,
            sent: None,
        });
        // Keep gate-free membership in memory only. A previous job must
        // drain before the queue can be dispatched without its gate.
        let untested = gate_free(candidates);
        // A later tested member can require a gate for a waived prefix.
        // Decide only after collecting the compatible group in queue order.
        let successor_len = if gate_free(following) {
            0
        } else {
            following.len()
        };
        let waived = untested
            && candidates
                .iter()
                .any(|c| c.flow.as_ref().is_some_and(crate::flow::Flow::test_waived));
        for (ask, _, judged) in statuses.iter_mut() {
            if candidates.iter().any(|c| c.ask.request == ask.request)
                && let Some(flow) = &mut judged.standing.flow
            {
                flow.describe_testing(!untested, waived);
            }
        }
        let without_gate = if untested { gate.take() } else { None };
        let left = left(statuses, candidates);
        // Rejudge the entire group. Any changed visit, parent, plan or member discards the
        // search: at once if a member left, and else once the running work has finished.
        if let (Some(old), Some(next)) = (active, &mut gate)
            && old.members == next.members
            && old.platforms == next.platforms
        {
            next.restart = old.restart.clone();
            next.sent = old.sent.clone();
            if let Some(search) = &old.search {
                if current {
                    next.search = Some(search.clone());
                } else {
                    next.restart();
                }
            }
        } else if let Some(next) = &mut gate {
            // A drained gate left its events behind but no longer owns
            // their jobs. Only an unchanged, saved gate keeps its ID, or
            // one that takes over the probe under way.
            let mut taken = false;
            if left && let Some(old) = active {
                taken = next.take_probe(old, jobs, current)?;
            }
            if !taken {
                next.restart();
            }
        }
        if let Some(old) = active.as_ref().filter(|old| gate.as_ref() != Some(*old)) {
            train.isolating = None;
            train.refused = None;
            train.alarm = None;
            train.held = None;
            if let Some(batch) = train.live {
                self.check_train_enabled(&lane.repo, batch)?;
            }
            let withdrawn = !gone.is_empty();
            if let Some(batch) = train.live
                && let Some(next) = &gate
            {
                // Keep a valid gate through a pause. A withdrawal still
                // retires its jobs, with no replacement until work resumes.
                if batch.limit() == 0 && !withdrawn {
                    self.hold_train(lane, r, s, asks, batch.held()).await?;
                    return Ok(ReconcileOutcome::Return);
                }
                // A changed prefix must fit anew. Preserve its order for
                // the next look after the old jobs have drained.
                if batch.limit() == 0
                    || (next.members != old.members && next.members.len() > batch.limit())
                {
                    gate = None;
                }
            }
            let replacement = gate
                .as_ref()
                .map_or(&old.members[0].staged.main, |g| &g.tip().merge);
            let carried = match &gate {
                Some(next) => next.keeps_work_of(Some(old))?,
                None => false,
            };
            let stops = (withdrawn || left) && !carried;
            if stops {
                self.keep_lease(&lane.repo, r, s).await?;
            }
            let reason = format!("ended: replaced by {replacement}");
            let stop = stops.then(|| (reason.as_str(), seconds(s.figures.ask_seconds)));
            let h = &self.hub;
            let drains = if carried {
                false
            } else if left && let Some(stop) = stop {
                // Also where nothing replaces it yet: a member that is back must not find
                // a search whose work was stopped.
                let ends = self
                    .cancellations
                    .give_up(&self.hub, &lane.repo, old, jobs, stop);
                Box::pin(ends).await?;
                false
            } else {
                let ended = self
                    .cancellations
                    .train_ended(h, &lane.repo, old, jobs, &answers, stop);
                Box::pin(ended).await?.is_none()
            };
            let tip = &old.tip().merge;
            train.rereads.clear();
            if rereads && !drains {
                if lane.rereads.as_ref().is_none_or(|(of, _)| of != tip) {
                    let until = self.now() + seconds(s.figures.risk_seconds);
                    lane.rereads = Some((tip.clone(), until));
                }
                lane.train_recheck_at = lane.rereads.as_ref().map(|(_, until)| *until);
                train.rereads = old.members.iter().map(|m| m.staged.pr).collect();
            } else if drains || unread.is_none() {
                lane.rereads = None;
            }
            if drains || rereads {
                train.draining = Some(tip.clone());
                plans.clear();
            } else {
                train.draining = None;
                if !carried && !train.plan_only {
                    // From here on nothing says what the old gate cost.
                    answers = self.mended(s, r, &lane.repo, old).await?;
                }
            }
        }
        if active.is_none() || gate == *active {
            lane.rereads = None;
        }
        if let Some(gate) = &gate {
            train.active = gate.members.len();
            if let Some(search) = gate.search.as_ref().filter(|_| !later) {
                train.isolating = Some(format!(
                    "isolating {}: testing the first {} of {} members",
                    search.failure,
                    gate.width(),
                    gate.members.len()
                ));
            }
        }
        if let Some(gate) = gate.as_ref().filter(|g| g.unit_train())
            && let Some(tip) = plans.get(gate.width() - 1)
        {
            // Kept compiles resolve both files together, including the
            // reviewed plan of a unit absent from the comparison base.
            if cfg.is_none() || gate.search.is_some() {
                let remote = lane.remotes.as_ref().context("no Git remotes")?;
                (_, train.planned) = crate::git::preview(tip.unit_plan(gate, &remote.ws)).await?;
            }
            train.targets = gate.whole()?;
        }
        if let Some(first) = train.members.first() {
            let remote = lane.remotes.as_ref().context("no Git remotes")?;
            ensure!(
                remote.ws.remote_ref(&remote.forge, MAIN).await?.as_ref()
                    == Some(&first.staged.main),
                "main moved during train formation"
            );
        }
        Ok(ReconcileOutcome::Ready(Box::new(Reconciled {
            gate,
            without_gate,
            answers,
            successor_len,
            listed,
        })))
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn commit_and_ahead<'f, 'a: 'f>(
        &'f self,
        lane: &'f mut Lane,
        r: &'f Repo,
        s: &'f Settings,
        asks: &'f [(LandAsk, (usize, usize))],
        lease: &'f str,
        order: &'f [Admission],
        active: &'f Option<TrainGate>,
        jobs: &'f TrainJobs,
        answers: &'f plan::Asked,
        recheck: &'f Option<crate::journal::TrainWait>,
        removed: &'f BTreeSet<String>,
        places: &'f BTreeMap<&'f String, usize>,
        deferred: &'f BTreeSet<&'a str>,
        waiting: &'f BTreeMap<&'f String, &'f Admission>,
        compiled_events: &'f BTreeMap<String, Message>,
        listed: &'f recheck::Listed,
        cfg: Option<crate::settings::CompileAhead>,
        limits: (usize, u32),
        pinned_first: bool,
        full_flow: bool,
        later: bool,
        successor_len: usize,
        parked: Option<Admission>,
        gate: &'f mut Option<TrainGate>,
        without_gate: &'f Option<TrainGate>,
        ready: Vec<Admission>,
        plans: &'f [Tip],
        candidates: &'f [Candidate<'a>],
        statuses: &'f [(&'a LandAsk, (usize, usize), Judged)],
        reviews: crate::journal::ReviewWait,
    ) -> futures::future::BoxFuture<'f, Result<Box<Committed>>> {
        Box::pin(self.commit_and_ahead_inner(
            lane,
            r,
            s,
            asks,
            lease,
            order,
            active,
            jobs,
            answers,
            recheck,
            removed,
            places,
            deferred,
            waiting,
            compiled_events,
            listed,
            cfg,
            limits,
            pinned_first,
            full_flow,
            later,
            successor_len,
            parked,
            gate,
            without_gate,
            ready,
            plans,
            candidates,
            statuses,
            reviews,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn commit_and_ahead_inner(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        asks: &[(LandAsk, (usize, usize))],
        lease: &str,
        order: &[Admission],
        active: &Option<TrainGate>,
        jobs: &TrainJobs,
        answers: &plan::Asked,
        recheck: &Option<crate::journal::TrainWait>,
        removed: &BTreeSet<String>,
        places: &BTreeMap<&String, usize>,
        deferred: &BTreeSet<&str>,
        waiting: &BTreeMap<&String, &Admission>,
        compiled_events: &BTreeMap<String, Message>,
        listed: &recheck::Listed,
        cfg: Option<crate::settings::CompileAhead>,
        limits: (usize, u32),
        pinned_first: bool,
        full_flow: bool,
        later: bool,
        successor_len: usize,
        parked: Option<Admission>,
        gate: &mut Option<TrainGate>,
        without_gate: &Option<TrainGate>,
        mut ready: Vec<Admission>,
        plans: &[Tip],
        candidates: &[Candidate<'_>],
        statuses: &[(&LandAsk, (usize, usize), Judged)],
        mut reviews: crate::journal::ReviewWait,
    ) -> Result<Box<Committed>> {
        let train = lane.train.as_mut().expect("preview");
        // New asks may follow the snapshot. Every surviving ask must still
        // occupy its original queue position, regardless of admission order.
        let mut slot = r.slot.lock().await;
        let journal = self.journal(&mut slot, &lane.repo, &s.figures).await?;
        journal.refresh().await?;
        let queue = journal.queue().asks();
        ensure!(
            journal.lease_token() == lease
                && asks.iter().all(|(a, (i, _))| queue.get(i - 1) == Some(a))
                && journal.train() == order
                && journal.train_gate() == active.as_ref()
                && journal.train_jobs() == jobs
                && journal.train_answers() == answers
                && journal.train_wait() == recheck.as_ref(),
            "train queue changed"
        );
        if train.live.is_some() && active.is_none() && (gate.is_some() || recheck.is_some()) {
            let current = self.settings.for_repo(&lane.repo);
            ensure!(
                (current.train_repositories.contains(&lane.repo)
                    || (current.write_v5 && lane.batch.single()))
                    && current.recipe_limits(&lane.repo) == limits,
                "train admission changed"
            );
            if let Some(recheck) = recheck {
                let unsettled = statuses
                    .iter()
                    .filter(|(_, _, judged)| {
                        !judged.prefix_conflict && judged.standing.train_recheck_pending()
                    })
                    .map(|(ask, _, _)| ask.request.as_str())
                    .collect();
                lane.train_recheck_at = recheck.until(
                    self.now(),
                    current.figures.train_recheck_seconds,
                    &unsettled,
                );
                if lane.train_recheck_at.is_some() {
                    train.active = 0;
                    train.isolating = Some("waiting for the previous train on the new main".into());
                    *gate = None;
                    // Keep the previous admissions in place across every look,
                    // including looks where none of them can stage yet.
                    let mut held = order.to_vec();
                    held.retain(|m| !removed.contains(&m.request));
                    held.extend(
                        ready
                            .into_iter()
                            .filter(|member| !places.contains_key(&member.request)),
                    );
                    ready = held;
                }
            }
            if gate.is_some()
                && !capacity::admit(
                    self.hub.as_ref(),
                    journal,
                    &lane.repo,
                    current.figures.trains,
                )
                .await?
            {
                train.isolating = Some("waiting for a place under figures.trains".into());
                *gate = None;
            }
        }
        if let Some(batch) = train.live {
            let replacing = (gate.is_some() && *gate != *active && train.draining.is_none())
                || (without_gate.is_some() && active.is_none() && !later);
            let mut enabled = self.check_train_enabled(&lane.repo, batch);
            if enabled.is_ok() && (replacing || (active.is_none() && recheck.is_some())) {
                let rules = self.settings.refresh_rules(self.hub.as_ref()).await;
                let settings = self.settings.for_repo(&lane.repo);
                let current = Batch::for_repo(rules, &lane.repo, &settings)?;
                if current != (batch, lane.flow_destination)
                    || self.check_train_enabled(&lane.repo, batch).is_err()
                    || (active.is_none() && settings.recipe_limits(&lane.repo) != limits)
                    // A label of a member can keep this gate from starting by now.
                    || (replacing && gate.is_some() && recheck::Listed::of(&settings) != *listed)
                {
                    enabled = Err(anyhow::anyhow!("train admission changed"));
                }
            }
            if let Err(e) = enabled {
                // No gate was saved. Leave the place free for another repository.
                if active.is_none() {
                    capacity::release(self.hub.as_ref(), journal, &lane.repo).await?;
                }
                return Err(e);
            }
        }
        train.again = train.draining.is_none()
            && ((active.is_some() && gate.is_none()) || (later && *gate != *active));
        if pinned_first {
            // Keep the admission order of the deferred asks for the next train.
            ready.extend(
                order
                    .iter()
                    .filter(|member| deferred.contains(member.request.as_str()))
                    .cloned(),
            );
        }
        let dispatch_free = active.is_none() && !later;
        let saved = if train.draining.is_some() {
            active.clone()
        } else {
            gate.clone()
        };
        // A denied place gives the proposed prefix no priority. A recheck
        // may already have restored the edit in the prior admission order.
        if let Some(edit) = parked
            && !ready.iter().any(|m| m.request == edit.request)
        {
            let at = saved.as_ref().map_or(0, |gate| gate.members.len());
            ready.insert(at, edit);
        }
        let waits: BTreeMap<_, _> = ready
            .iter()
            .filter_map(|m| m.recipe_wait.map(|waited| (m.staged.pr, waited)))
            .collect();
        // A due edit has the standalone gate's status. Until that gate
        // pins, keep the count for the same visit in the admission order.
        if saved.is_none()
            && let Some(first) = ready.first_mut()
            && let Some(old) = waiting.get(&first.request)
            && first.visit == old.visit
            && first.staged.head == old.staged.head
        {
            first.recipe_wait = old.recipe_wait;
        }
        journal.save_train(ready, saved, reviews).await?;
        reviews = journal.review_wait().clone();
        // Admission and release changed the revisions of the affected
        // entries. Keep this fenced snapshot for dispatch and isolation.
        let revised = journal.queue().asks().to_vec();
        train.refusals = journal.train_refusals();
        let answers = journal.train_answers().clone();
        let jobs = journal.train_jobs().clone();
        let spent = journal.train_spent();
        let mut kept_progress = None;
        let mut review = review::Check {
            minutes: 20,
            ..Default::default()
        };
        if let Some(gate) = gate.as_ref() {
            for (ask, _, judged) in statuses {
                if !gate.members.iter().any(|m| m.request == ask.request) {
                    continue;
                }
                review.held |= !judged.standing.only_gate_open() && !judged.standing.holds();
                if judged.standing.review_wait().is_some() {
                    review.missing.insert(ask.request.clone());
                    if let Some(flow) = &judged.standing.flow {
                        review.minutes = flow.minutes;
                    }
                }
            }
        }
        if let (Some(config), Some(batch), Some(current)) = (cfg, train.live, gate.as_ref())
            && train.draining.is_none()
            && !plans.is_empty()
            && current.search.is_none()
        {
            let view = &candidates[current.width() - 1].view;
            let events =
                complete_originals(&view.events, &view.passed).map_err(anyhow::Error::msg)?;
            let remote = lane.remotes.as_ref().context("no Git remotes")?;
            let look = ahead::Look {
                config,
                settings: s,
                remote,
                gate: current,
                later,
                pinned: pinned_first || (full_flow && successor_len > 0),
                batch,
                events: &events,
                compiled_events,
                successor: successor_len,
            };
            let result = Box::pin(self.ahead(journal, look, train, &mut review)).await;
            if !later {
                lane.train_recheck_at = review.due;
            }
            kept_progress = Some(result?);
        } else if cfg.is_some()
            && journal.train_gate().is_none()
            && !journal.ahead().rows.is_empty()
            && journal.train_wait().is_none()
        {
            self.clean_ahead(journal, &s.figures, true).await?;
        }
        let failed_compile = match train.failed_compile.take() {
            Some((index, failure)) => {
                train.again = true;
                let prefix = journal
                    .ahead()
                    .rows
                    .get(..=index)
                    .context("lost failed prefix")?
                    .to_vec();
                Some((index, failure, prefix))
            }
            None => None,
        };
        drop(slot);
        Ok(Box::new(Committed {
            revised,
            answers,
            jobs,
            spent,
            reviews,
            kept_progress,
            review,
            waits,
            dispatch_free,
            failed_compile,
        }))
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn refuse_failed_compile<'f, 'a: 'f>(
        &'f self,
        lane: &'f mut Lane,
        r: &'f Repo,
        s: &'f Settings,
        lease: &'f str,
        gate: &'f Option<TrainGate>,
        revised: &'f [LandAsk],
        candidates: Vec<Candidate<'a>>,
        following: Vec<Candidate<'a>>,
        index: usize,
        failure: plan::TrainFailure,
        prefix: Vec<crate::ahead::Position>,
    ) -> futures::future::BoxFuture<'f, Result<()>> {
        Box::pin(self.refuse_failed_compile_inner(
            lane, r, s, lease, gate, revised, candidates, following, index, failure, prefix,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn refuse_failed_compile_inner(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        lease: &str,
        gate: &Option<TrainGate>,
        revised: &[LandAsk],
        mut candidates: Vec<Candidate<'_>>,
        following: Vec<Candidate<'_>>,
        index: usize,
        failure: plan::TrainFailure,
        prefix: Vec<crate::ahead::Position>,
    ) -> Result<()> {
        let remote = lane.remotes.as_ref().context("no Git remotes")?;
        candidates.extend(following);
        let contributing = candidates.get(..=index).context("missing compile visits")?;
        let mut through = u64::MAX;
        for (row, candidate) in prefix.iter().zip(contributing) {
            let m = &row.member;
            ensure!(
                candidate.ask.request == m.request,
                "compile visit order changed"
            );
            let answered = &candidate.answered;
            through = through.min(candidate.view.through);
            let fresh = remote.ask(Some((m.staged.pr, &answered.issues))).await?;
            if fresh.receiver != answered.receiver
                || !fresh.source.is_some_and(|v| {
                    v.head == m.staged.head
                        && v.visit == m.visit
                        && v.visit == answered.visit
                        && v.facts == answered.facts
                })
            {
                return Ok(());
            }
        }
        let main = &prefix[0].member.staged.main;
        if remote.ws.remote_ref(&remote.forge, MAIN).await?.as_ref() != Some(main) {
            return Ok(());
        }
        let made = self.evidence.read().made();
        let mut slot = r.slot.lock().await;
        let journal = self.journal(&mut slot, &lane.repo, &s.figures).await?;
        let record = failure.evidence(self.hub.as_ref()).await?;
        journal.refresh().await?;
        ensure!(
            journal.lease_token() == lease
                && journal.train_gate() == gate.as_ref()
                && journal.ahead().rows.starts_with(&prefix)
                && prefix[index]
                    .jobs
                    .iter()
                    .any(|job| job.id == failure.request && job.build() == failure.build)
                && prefix.iter().enumerate().all(|(i, row)| {
                    journal.train().get(i).is_some_and(|m| {
                        m.request == row.member.request
                            && m.staged == row.member.staged
                            && m.visit == row.member.visit
                    }) && revised.iter().any(|a| {
                        a.request == row.member.request
                            && a.head == row.member.staged.head
                            && journal.queue().asks().contains(a)
                    })
                }),
            "compile prefix changed during refusal"
        );
        let member = &prefix[index].member;
        let ask = revised
            .iter()
            .find(|a| a.request == member.request)
            .context("failed member left")?;
        let why = plan::TrainFailure::told(&[(&failure, record)], ask, "");
        let (through, _) = self.train_tail(contributing, through).await?;
        ensure!(
            contributing.iter().all(|c| c.view.through <= through),
            "compile history moved back"
        );
        let aside = aside::set_aside(ask, &member.visit, (through, made), &why)?;
        self.check_train_figures(s, &lane.repo, lane.batch)?;
        journal
            .refuse_compile(ask, refused(ask, isolate::FAILED, &why, Some(main)), aside)
            .await?;
        Ok(())
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn resolve_gate<'f, 'a: 'f>(
        &'f self,
        lane: &'f mut Lane,
        r: &'f Repo,
        s: &'f Settings,
        gate: Option<TrainGate>,
        without_gate: Option<TrainGate>,
        dispatch_free: bool,
        later: bool,
        plans: &'f mut Vec<Tip>,
        candidates: &'f [Candidate<'a>],
        statuses: &'f mut [(&'a LandAsk, (usize, usize), Judged)],
        saved: (&'f TrainJobs, &'f plan::Asked, (usize, bool)),
        kept_progress: Option<Progress>,
        reviews: &'f mut crate::journal::ReviewWait,
        review: &'f mut review::Check,
    ) -> futures::future::BoxFuture<'f, Result<ResolveOutcome>> {
        Box::pin(self.resolve_gate_inner(
            lane,
            r,
            s,
            gate,
            without_gate,
            dispatch_free,
            later,
            plans,
            candidates,
            statuses,
            saved,
            kept_progress,
            reviews,
            review,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn resolve_gate_inner<'a>(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        gate: Option<TrainGate>,
        without_gate: Option<TrainGate>,
        dispatch_free: bool,
        later: bool,
        plans: &mut Vec<Tip>,
        candidates: &[Candidate<'a>],
        statuses: &mut [(&'a LandAsk, (usize, usize), Judged)],
        (jobs, answers, spent): (&TrainJobs, &plan::Asked, (usize, bool)),
        kept_progress: Option<Progress>,
        reviews: &mut crate::journal::ReviewWait,
        review: &mut review::Check,
    ) -> Result<ResolveOutcome> {
        let train = lane.train.as_mut().expect("preview");
        let mut failed = None;
        let mut passed = without_gate.filter(|_| dispatch_free).map(|group| {
            train.active = group.members.len();
            Box::new(TrainWork {
                stack: None,
                gate: group,
                passes: vec![],
            })
        });
        // Verdicts received since the first decision wake a new round.
        // This pass only updates admissions and statuses.
        if let Some(gate) = gate.filter(|_| !later && !plans.is_empty()) {
            let remote = lane.remotes.as_ref().context("no Git remotes")?;
            let index = gate.width() - 1;
            let view = &candidates[index].view;
            let plan = plans.swap_remove(index);
            ensure!(
                plan.platforms == gate.platforms,
                "different probe platforms"
            );
            let saved = (jobs, answers, spent);
            let progress = match kept_progress {
                Some(progress) => progress,
                None => {
                    let progress = self
                        .train_gate(s, r, remote, &gate, plan, view, saved, train)
                        .await?;
                    if review.update(reviews, self.now(), &progress) {
                        let mut slot = r.slot.lock().await;
                        let journal = self.journal(&mut slot, &lane.repo, &s.figures).await?;
                        journal.save_review_wait(&gate, reviews.clone()).await?;
                    }
                    lane.train_recheck_at = review.due;
                    train.again |= review.expired;
                    progress
                }
            };
            match progress {
                Progress::Waiting => {}
                // Replacement can make the proof complete while a
                // superseded automatic test is still running.
                Progress::Passed(_)
                    if self
                        .cancellations
                        .train_ended(&self.hub, &lane.repo, &gate, jobs, answers, None)
                        .await?
                        .is_none() =>
                {
                    train.draining = Some(gate.tip().merge.clone());
                }
                Progress::Passed(_) if review.held => {
                    train.isolating = Some(match lane.train_recheck_at {
                        Some(due) => format!(
                            "train gate passed, waiting for review until {}",
                            hgl_ai_kit::clock::utc_stamp(due)
                        ),
                        None if review.expired => "review wait expired, forming a new train".into(),
                        None => "train gate passed, waiting for landing proofs".into(),
                    });
                }
                Progress::Passed(work) => passed = Some(work),
                Progress::Narrow(failed) => {
                    if self
                        .isolate(s, r, remote, &gate, train, candidates, failed)
                        .await?
                    {
                        train.again = true;
                        return Ok(ResolveOutcome::Return);
                    }
                }
            }
        }
        // Both paths publish the same final judgement, then settle the
        // push before reporting a receiver refusal on line 9.
        if let Some(work) = passed {
            train.passed = true;
            if train.dispatch {
                let result = self
                    .dispatch_passed(lane, r, s, *work, candidates, statuses)
                    .await;
                match result {
                    Err(e) if e.is::<crate::journal::PushRefused>() => {
                        lane.refused_push = true;
                        let train = lane.train.as_mut().expect("preview");
                        train.refusals = train.refusals.saturating_add(1);
                        failed = Some(e);
                    }
                    Ok(()) => return Ok(ResolveOutcome::Return),
                    Err(e) => return Err(e),
                }
            } else {
                train.proofs = work.passes;
            }
        }
        Ok(ResolveOutcome::Publish(failed))
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn publish_statuses<'f, 'a: 'f>(
        &'f self,
        lane: &'f mut Lane,
        r: &'f Repo,
        s: &'f Settings,
        asks: &'f [(LandAsk, (usize, usize))],
        candidates: &'f [Candidate<'a>],
        statuses: Vec<(&'a LandAsk, (usize, usize), Judged)>,
        waits: &'f BTreeMap<u64, u32>,
        limits: (usize, u32),
        survey: &'f crate::journal::Survey,
        failed: Option<&'f anyhow::Error>,
    ) -> futures::future::BoxFuture<'f, Result<()>> {
        Box::pin(self.publish_statuses_inner(
            lane, r, s, asks, candidates, statuses, waits, limits, survey, failed,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn publish_statuses_inner(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        asks: &[(LandAsk, (usize, usize))],
        candidates: &[Candidate<'_>],
        mut statuses: Vec<(&LandAsk, (usize, usize), Judged)>,
        waits: &BTreeMap<u64, u32>,
        limits: (usize, u32),
        survey: &crate::journal::Survey,
        failed: Option<&anyhow::Error>,
    ) -> Result<()> {
        let train = lane.train.as_mut().expect("preview");
        train.see_passed_over(asks.iter().map(|(ask, _)| ask), &lane.passed_over);
        // Here the group is settled and saved, so this look delays neither.
        for (ask, _, judged) in &mut statuses {
            if judged.minimum_elsewhere() {
                self.keep_lease(&lane.repo, r, s).await?;
                self.minimum_on_main(lane, s, ask, judged, survey).await;
            }
        }
        for (ask, place, mut judged) in statuses {
            let (note, position) = {
                let train = lane.train.as_ref().expect("preview");
                train.describe(ask.pr, &mut judged);
                (
                    train.notes.get(&ask.pr).cloned(),
                    train
                        .members
                        .iter()
                        .position(|m| m.staged.pr == ask.pr)
                        .map(|i| i + 1),
                )
            };
            if let Some(e) = failed
                && judged
                    .standing
                    .flow
                    .as_ref()
                    .is_some_and(|f| f.mark.is_some())
                && candidates.iter().any(|c| c.ask.request == ask.request)
            {
                judged.standing.replace(9, on(9, format!("{e:#}")));
            }
            if let Some(waited) = waits.get(&ask.pr) {
                judged
                    .standing
                    .replace(5, on(5, solo::reason(*waited, limits)));
            }
            let body = self.status_now(ask, &mut judged, place).await?;
            if self.tell(lane, r, s, ask, body).await?
                && let Some(note) = note
            {
                tracing::info!(repo=%ask.repo,pr=ask.pr,position=?position,work=%note,"stack progress");
            }
        }
        Ok(())
    }
}
