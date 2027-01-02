use super::*;
use crate::journal::TrainGate;

#[cfg(feature = "integration")]
tokio::task_local! {
    /// Set while the timer of [Lander::recheck_risk] waits. It runs beside the rounds, so a
    /// scripted clock must not take its wait for the end of one.
    pub static RISK_RETRY: ();
    /// Set while a landing loop rests between two rounds, however long.
    pub static ROUND_REST: ();
}

struct Prepared {
    asks: Vec<(LandAsk, (usize, usize))>,
    refusing: Option<LandAsk>,
    pinned_gate: Option<TrainGate>,
    trouble: Option<String>,
    behind: Option<String>,
}

impl Lander {
    /// No worker may outlive the run whose EVT places it holds.
    pub async fn work(self: &Arc<Self>) -> Result<()> {
        let mut workers = tokio::task::JoinSet::new();
        let figures = || self.settings.current().figures;
        let result = tokio::select! {
            biased;
            ended = self.watch_evt() => ended,
            ended = self.merges() => ended,
            ended = self.cancellations.redeliver(&self.hub, figures) => ended,
            ended = self.serve(&mut workers) => ended,
        };
        workers.shutdown().await;
        result
    }

    /// Ends once EVT was made again. What a start could not save of the
    /// bridge's stream is tried again here, before there is a loss.
    pub(super) async fn watch_evt(&self) -> Result<()> {
        // A writer waiting for I/O must not delay cancellation on a remake.
        tokio::select! {
            biased;
            ended = self.check_evt() => ended,
            ended = self.maintain_history() => ended,
        }
    }

    async fn check_evt(&self) -> Result<()> {
        loop {
            if let Err(e) = self.same_evt().await
                && e.is::<Remade>()
            {
                return Err(e);
            }
            let figures = self.settings.current().figures;
            let again = self.now() + seconds(figures.recheck_seconds);
            let clock = self.hub.clock();
            tokio::select! {
                () = self.remade.notified() => {}
                () = clock.until(again) => {}
            }
        }
    }

    async fn maintain_history(&self) -> Result<()> {
        loop {
            self.save_seats().await;
            let _ = self.settings.refresh_rules(self.hub.as_ref()).await;
            let figures = self.settings.current().figures;
            {
                let mut history = self.history.lock().await;
                let result = history.maintain(&figures).await;
                history.report_mend(&self.mended);
                if let Err(e) = result {
                    if e.is::<Remade>() {
                        return Err(e);
                    }
                    tracing::warn!(why = %redact(&e.to_string()), "evidence maintenance failed");
                }
            }
            let again = self.now() + seconds(figures.recheck_seconds);
            self.hub.clock().until(again).await;
        }
    }

    pub(super) async fn save_seats(&self) {
        let lacks = self.history.lock().await.lacks_seats();
        let Some(made) = lacks else { return };
        let Some(seats) = crate::history::seats(self.hub.as_ref(), made).await else {
            return;
        };
        if let Err(e) = self.history.lock().await.save_seats(seats).await {
            let why = redact(&e.to_string());
            tracing::warn!(%why, "the time of the seat documents is not saved");
        }
    }

    /// One loop for each repository.
    async fn serve(self: &Arc<Self>, loops: &mut tokio::task::JoinSet<()>) -> Result<()> {
        let rounds = Arc::new(Rounds::default());
        let mut known = BTreeSet::new();
        loop {
            let s = self.settings.current();
            match self.served(&s).await {
                Ok(names) => {
                    self.note("", None);
                    for name in names {
                        if known.insert(name.clone()) {
                            let lander = self.clone();
                            let rounds = rounds.clone();
                            loops.spawn(async move { lander.keep(name, rounds).await });
                        }
                    }
                }
                Err(e) => self.note("", Some(e.to_string())),
            }
            let again = self.now() + seconds(s.figures.recheck_seconds);
            let clock = self.hub.clock();
            tokio::select! {
                Some(_) = loops.join_next() => anyhow::bail!("a landing loop ended"),
                () = clock.until(again) => {}
            }
        }
    }

    async fn keep(&self, name: String, rounds: Arc<Rounds>) {
        let repo = self.repo(&name);
        tokio::select! {
            () = self.rounds(name, &rounds, &repo) => {}
            () = self.recheck_risk(&repo) => {}
        }
    }

    /// Wait one retry interval after each attempt, rotating held roots. Neither the slot
    /// nor the landing loop waits for Forge. A restart reads the journal.
    pub(super) async fn recheck_risk(&self, repo: &Repo) {
        let mut last = String::new();
        loop {
            let figures = self.settings.current().figures;
            let clock = self.hub.clock();
            let retry = clock.until(self.now() + seconds(figures.retry_seconds));
            #[cfg(feature = "integration")]
            let retry = RISK_RETRY.scope((), retry);
            retry.await;
            let (ask, stay, until) = {
                let slot = repo.slot.lock().await;
                let Some(journal) = slot.journal.as_ref() else {
                    continue;
                };
                let held = &journal.review_wait().risk;
                let roots = journal
                    .queue()
                    .asks()
                    .iter()
                    .filter(|a| held.contains_key(&a.request));
                let Some(ask) = roots.min_by_key(|a| (a.request <= last, &a.request)) else {
                    continue;
                };
                (
                    ask.clone(),
                    held[&ask.request].stay,
                    journal
                        .until()
                        .min(self.now() + seconds(figures.risk_seconds)),
                )
            };
            last = ask.request.clone();
            let target = Target {
                repo: &ask.repo,
                pr: ask.pr,
                head: &ask.head,
                issue: ask.task(),
                main: "",
            };
            match risk::recheck(self.hub.as_ref(), target, stay, until).await {
                Ok(true) => repo.news.send_modify(|n| *n += 1),
                Ok(false) => {}
                Err(e) => {
                    tracing::debug!(pr = ask.pr, why = %redact(&e.to_string()), "held risk refresh deferred")
                }
            }
        }
    }

    async fn rounds(&self, name: String, rounds: &Rounds, repo: &Repo) {
        let mut news = repo.news.subscribe();
        let mut lane = Lane::new(name);
        let mut warned = BTreeSet::<String>::new();
        loop {
            let permit = rounds.enter(&self.settings).await;
            news.borrow_and_update();
            let result = Box::pin(self.round(&mut lane)).await;
            drop(permit);
            let Some(next) = self
                .after_round(&mut lane, &mut warned, &mut news, result)
                .await
            else {
                continue;
            };
            let clock = self.hub.clock();
            let rest = clock.until(next);
            #[cfg(feature = "integration")]
            let rest = ROUND_REST.scope((), rest);
            tokio::select! {
                changed = news.changed() => if changed.is_err() { return; },
                () = rest => {}
            }
        }
    }

    /// Reconcile health before any lease wait or immediate retry.
    /// Return the next deadline, or None to re-enter admission now.
    pub(super) async fn after_round(
        &self,
        lane: &mut Lane,
        warned: &mut BTreeSet<String>,
        news: &mut watch::Receiver<u64>,
        result: Result<(bool, Option<String>)>,
    ) -> Option<Time> {
        let figures = self.settings.current().figures;
        // Give each PR its own health entry and room for its reason.
        let alarms = lane.stale_evidence(self.now(), figures.not_ready_seconds);
        for key in warned.iter() {
            if !alarms.contains_key(key) {
                self.note(key, None);
            }
        }
        warned.clear();
        for (key, why) in alarms {
            self.note(&key, Some(why));
            warned.insert(key);
        }
        // A busy lease consumes neither a slot nor a round permit.
        // Re-enter the queue with fresh settings after release or expiry.
        let result = if result.as_ref().is_err_and(held_elsewhere) {
            match self.wait_lease_or_news(&lane.repo, news).await {
                Ok(()) => return None,
                Err(e) => Err(e),
            }
        } else {
            result
        };
        let retry = lane.retry_delay(&figures);
        let (wait, why) = match result {
            Ok((true, _)) => return None,
            // Refresh the lease well inside its time.
            Ok((false, None)) => {
                let most = (figures.lease_seconds / figures.lease_refreshes).max(1);
                (figures.recheck_seconds.min(most), None)
            }
            Ok((false, why)) => (retry, why),
            Err(e) => (retry, Some(format!("{e:#}"))),
        };
        // A normal gate wait must not change the retry or lease refresh interval.
        let why = match (lane.gate_wait.take(), why) {
            (Some(wait), Some(other)) => Some(beside(&wait, &other)),
            (wait, other) => wait.or(other),
        };
        self.note(&lane.repo, lane.with_stop(why));
        let next = self.now() + seconds(wait);
        Some(lane.train_recheck_at.map_or(next, |due| next.min(due)))
    }

    /// Look at every ask once. `true`: look again now. An ask that waits for
    /// evidence holds up no other. One whose gate is under way lands before those after
    /// it that are not independent of it ([Stack::held_up]). Those that lack their gate alone get one, in the order of landing
    /// ([Ahead], [stack::order]).
    pub(super) async fn round(&self, lane: &mut Lane) -> Result<(bool, Option<String>)> {
        lane.main_wait.clear();
        lane.train_recheck_at = None;
        lane.gate_wait = None;
        lane.refused_push = false;
        let rules = self.settings.refresh_rules(self.hub.as_ref()).await;
        let s = self.settings.for_repo(&lane.repo);
        let r = self.repo(&lane.repo);
        // An error leaves the workspace, with the history that it has fetched.
        let held = lane.remotes.as_ref();
        let new = self.site.remotes(&lane.repo, &s, held).await?;
        if let Some(new) = new {
            lane.merges.clear();
            lane.remotes = Some(new);
            (lane.mark, lane.kept) = (None, None);
            r.slot.lock().await.fence = None;
        }
        let remotes = lane.remotes.as_mut().context("no Git remotes")?;
        remotes
            .ws
            .set_timeout(std::time::Duration::from_secs(s.figures.git_seconds.into()));
        let file = landing_file(&s);
        // Unreadable settings do not say whose `main` it is. A repository that was
        // served stays so: no push gets past them, and an earlier one is settled.
        let followed = match &file {
            Ok(file) => follow::is_followed(file, &lane.repo),
            Err(_) => !lane.served,
        };
        if followed {
            lane.ahead_stop = None;
            let file = file?;
            return self.round_followed(lane, &r, &s, &file).await;
        }
        if !lane.served {
            follow::end(self.hub.as_ref(), &lane.repo).await?;
            lane.served = true;
        }
        (lane.batch, lane.flow_destination) = Batch::for_repo(rules, &lane.repo, &s)?;
        let Prepared {
            mut asks,
            refusing,
            pinned_gate,
            mut trouble,
            behind,
        } = self.round_prepare(lane, &r, &s, &file).await?;
        let open = asks.iter().map(|(ask, _)| ask).chain(&refusing);
        let open: BTreeSet<_> = open.map(|a| a.request.clone()).collect();
        let open = |request: &String| open.contains(request);
        lane.stale.retain(|request, _| open(request));
        lane.unproven.retain(|request, _| open(request));
        lane.untaken.retain(open);
        lane.taken.retain(|(request, _)| open(request));
        lane.wide_begun.retain(|request, _| open(request));
        lane.wide_idle.retain(open);
        for gates in &mut lane.pending_gates {
            gates.retain(|row| open(&row.request));
        }
        lane.pending_gates.retain(|gates| !gates.is_empty());
        lane.merges.retain(|request, _| open(request));
        lane.changes.retain(|request, _| open(request));
        lane.passed_over.retain(|request, _| open(request));
        lane.asked.retain(|_, (request, _)| open(request));
        // As soon as a head is known: evidence counts only from here on.
        let selected = s.train_repositories.contains(&lane.repo) || lane.flow_destination;
        let enabled = selected && lane.batch.allows_train(pinned_gate.is_some());
        let prioritize = match &lane.train {
            Some(train) => train.dispatches(),
            None => enabled,
        };
        // A pinned head can contain a queued ancestor whose own flow
        // proofs are still missing. Check the full queue before dispatch.
        // Formation still takes gate membership from the saved admissions.
        let pinned_gate = pinned_gate.as_ref().filter(|_| prioritize);
        let pinned_pulls = pinned_gate.map(|gate| {
            let mut pulls = gate
                .members
                .iter()
                .map(|m| m.staged.pr)
                .collect::<BTreeSet<_>>();
            if lane.flow_destination {
                pulls.extend(asks.iter().map(|(ask, _)| ask.pr));
            }
            pulls
        });
        // Before any landing of this round, so that the events keep the order of `main`.
        let remotes = lane.remotes.as_ref().context("no Git remotes")?;
        let (more, unrecorded) = match self.by_hand(&lane.repo, remotes, &file).await {
            Ok(more) => (more, None),
            Err(e) => {
                let why = format!("{UNRECORDED}: {e:#}");
                (false, Some(why))
            }
        };
        let mut conflicts = BTreeSet::new();
        if (lane.train.is_some() || enabled)
            && trouble.is_none()
            && unrecorded.is_none()
            && file.is_ok()
        {
            let scope = |pr| pinned_pulls.as_ref().is_none_or(|set| set.contains(&pr));
            self.check_main(lane, &r, &s, &mut asks, &mut conflicts, scope)
                .await?;
        }
        let remotes = lane.remotes.as_ref().context("no Git remotes")?;
        let mut refused_visits = BTreeSet::new();
        let own = Own {
            train_tip: lane.train_tip.as_deref(),
            sent: &lane.sent,
        };
        let mut unseen = self
            .see(
                &mut lane.visits,
                &lane.repo,
                remotes,
                &asks,
                own,
                &mut refused_visits,
                &conflicts,
                pinned_pulls.as_ref(),
            )
            .await;
        if unseen.is_ok()
            && lane.train.is_none()
            && !selected
            && let Some(pr) = refused_visits.first()
        {
            let why = "the forge's receiver does not answer about it";
            unseen = Err(anyhow::anyhow!("the visit of #{pr} is not known: {why}"));
        }
        let skip: BTreeSet<u64> = asks
            .iter()
            .map(|(ask, _)| ask.pr)
            .chain(refusing.iter().map(|ask| ask.pr))
            .collect();
        let live = lane.train.is_none() && (selected || lane.train_tip.is_some());
        let (mut again, mut why) = 'asked: {
            if live && !enabled {
                let finished =
                    if selected && lane.batch == Batch::Unavailable && lane.train_tip.is_some() {
                        // A failed read cannot revoke a saved gate or its reservation.
                        trouble.get_or_insert_with(|| lane.batch.held().into());
                        false
                    } else {
                        let mut slot = r.slot.lock().await;
                        let journal = self.journal(&mut slot, &lane.repo, &s.figures).await?;
                        self.drain_train(journal, &lane.repo).await?
                    };
                if selected {
                    self.hold_train(lane, &r, &s, &asks, lane.batch.held())
                        .await?;
                }
                break 'asked self
                    .finish_round(lane, finished, more, trouble, unseen, behind, unrecorded);
            }
            if lane.train.is_none() && lane.train_tip.is_none() {
                // Only journals with an admission in progress touch the roster.
                let mut slot = r.slot.lock().await;
                let journal = self.journal(&mut slot, &lane.repo, &s.figures).await?;
                train::capacity::release(self.hub.as_ref(), journal, &lane.repo).await?;
            }
            if live {
                // Visit uncertainty forbids admission and dispatch. It need
                // not reserve a place for a gate that nobody can still use.
                if unseen.is_err() && lane.train_tip.is_some() {
                    let mut slot = r.slot.lock().await;
                    let journal = self.journal(&mut slot, &lane.repo, &s.figures).await?;
                    let queued = journal.queue().asks();
                    if let Some(gate) = journal.train_gate()
                        && gate.members.iter().all(|m| {
                            refused_visits.contains(&m.staged.pr)
                                || !queued.iter().any(|a| a.request == m.request)
                        })
                    {
                        self.drain_train(journal, &lane.repo).await?;
                    }
                }
                file?;
                if lane.train_tip.is_none() && !asks.is_empty() {
                    self.flush_pending_gates(lane, &r, &s).await?;
                    if let Some(wait) = self
                        .cancellations
                        .gate_wait(self.hub.as_ref(), &lane.repo)
                        .await?
                    {
                        self.hold_train(lane, &r, &s, &asks, &wait).await?;
                        lane.gate_wait = Some(wait);
                        break 'asked self
                            .finish_round(lane, false, more, trouble, unseen, behind, unrecorded);
                    }
                }
            }
            if lane.train.is_some() || (live && (!asks.is_empty() || lane.train_tip.is_some())) {
                unseen?;
                ensure!(
                    trouble.is_none() && unrecorded.is_none(),
                    "cannot form a train while settlement or merge recording is incomplete"
                );
                break 'asked self
                    .round_train(
                        lane,
                        &r,
                        &s,
                        &mut asks,
                        &mut conflicts,
                        &mut refused_visits,
                        pinned_gate,
                        pinned_pulls.as_ref(),
                        live,
                        more,
                        behind,
                    )
                    .await?;
            }
            ensure!(lane.train_tip.is_none(), "a train still owns the gate");
            self.round_individual(
                lane, &r, &s, asks, more, trouble, unseen, behind, unrecorded,
            )
            .await?
        };
        if !again {
            self.judge_ready(lane, &r, &s, &skip, &mut why).await?;
            if lane.unread {
                again = true;
                self.note(&lane.repo, lane.with_stop(why.clone()));
            }
        }
        Ok((again, why))
    }

    #[inline(never)]
    fn round_followed<'f>(
        &'f self,
        lane: &'f mut Lane,
        r: &'f Repo,
        s: &'f Settings,
        file: &'f Value,
    ) -> futures::future::BoxFuture<'f, Result<(bool, Option<String>)>> {
        Box::pin(self.round_followed_inner(lane, r, s, file))
    }

    async fn round_followed_inner(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        file: &Value,
    ) -> Result<(bool, Option<String>)> {
        let remotes = lane.remotes.as_ref().context("no Git remotes")?;
        lane.served = false;
        // Held during the look, so that no merge event is set aside in the middle of it.
        let mut slot = r.slot.lock().await;
        let hub = self.hub.as_ref();
        // A switch can interrupt either roster write. Drain under
        // lease, without asking the receiver or moving any ref.
        // Its error waits, as the merges of the other lander do not.
        let drain = self.drain_followed(&mut slot, &lane.repo, &s.figures).await;
        if slot.journal.is_some() {
            self.let_go(&lane.repo, &mut slot).await;
        }
        // No question to the receiver and no mark either: both are pushes.
        let by = follow::By::Followed;
        let look = follow::look(hub, remotes, file, &lane.repo, by, &self.mended);
        Box::pin(look).await?;
        drain?;
        Ok((false, None))
    }

    #[inline(never)]
    fn round_prepare<'f>(
        &'f self,
        lane: &'f mut Lane,
        r: &'f Repo,
        s: &'f Settings,
        file: &'f Result<Value>,
    ) -> futures::future::BoxFuture<'f, Result<Prepared>> {
        Box::pin(self.round_prepare_inner(lane, r, s, file))
    }

    async fn round_prepare_inner(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        file: &Result<Value>,
    ) -> Result<Prepared> {
        let remotes = lane.remotes.as_ref().context("no Git remotes")?;
        let mut trouble = None;
        lane.stuck = None;
        lane.unread = false;
        lane.gate_records.lock().expect("recorded").clear();
        let (asks, refusing, stated, pinned_gate, stop) = {
            {
                let mut slot = r.slot.lock().await;
                // A changed lease length needs another lease.
                if slot.journal.is_some() && slot.lease_seconds != s.figures.lease_seconds {
                    self.let_go(&lane.repo, &mut slot).await;
                }
            }
            let mut slot = match self.free_slot(r, &lane.repo, &s.figures).await {
                Ok(slot) => slot,
                Err(e) => {
                    return Err(
                        renewable(&lane.repo, remotes, e, s.figures.receiver_error_chars).await,
                    );
                }
            };
            let journal = self.journal(&mut slot, &lane.repo, &s.figures).await?;
            let show = |j: &Journal| self.show_count(&lane.repo, j);
            let settled = self.settle(journal, remotes, show).await;
            self.show_count(&lane.repo, journal);
            let unsettled = settled.is_err();
            let stated = match settled {
                Ok(()) => match journal.state_owed().await {
                    Ok(owed) => {
                        trouble = owed;
                        journal.state_refusal().await
                    }
                    Err(e) => Err(e),
                },
                Err(e) => Err(e),
            };
            let entry = s.compile_ahead.get(&lane.repo);
            let stop = journal
                .ahead()
                .stop(entry)
                .map(crate::ahead::Stopped::alarm);
            if !unsettled {
                if stop.is_none() && journal.ahead().stopped.is_some() {
                    let mut book = journal.ahead().clone();
                    book.stopped = None;
                    journal.save_ahead(&book).await?;
                }
                if !journal.ahead().rows.is_empty() || !journal.ahead().retired.is_empty() {
                    let discard =
                        journal.queue().asks().is_empty() || entry.is_none() || stop.is_some();
                    self.clean_ahead(journal, &s.figures, discard).await?;
                }
            }
            let queue = journal.queue();
            let word = |a: &LandAsk| Some((a.request.clone(), queue.word(&a.request)?));
            lane.words = queue.asks().iter().filter_map(word).collect();
            let life = |a: &LandAsk| Some((a.request.clone(), queue.life(&a.request)?));
            lane.lives = queue.asks().iter().filter_map(life).collect();
            lane.gates = journal.gates().to_vec();
            lane.sent = journal.sent().to_vec();
            lane.train_tip = journal.train_gate().map(|g| g.tip().merge.clone());
            // Each with its place, which one that is over still counts for.
            let of = queue.asks().len();
            let all = queue.asks().iter().cloned().enumerate();
            let mut asks: Vec<_> = all.map(|(i, ask)| (ask, (i + 1, of))).collect();
            let refusing = journal.refusing().cloned();
            match stated {
                Ok(()) => {}
                // Its event cannot be stated. It is over all the same, and
                // holds up no other ask. A push that is not settled does.
                Err(e) if refusing.is_some() && !unsettled && !lease_lost(&e) => {
                    let said = refusing.as_ref().map(|ask| unstated(ask, &e));
                    let e = said.unwrap_or(e);
                    let is_over = |a: &mut (LandAsk, _)| Some(&a.0) == refusing.as_ref();
                    let over: Vec<_> = asks.extract_if(.., is_over).collect();
                    let told =
                        self.tell_all(journal, &mut lane.stale, &lane.words, lane.batch, &over, &e);
                    if let Err(untold) = told.await {
                        let why = redact(&untold.to_string());
                        tracing::warn!(repo = lane.repo, %why, "status not sent");
                    }
                    trouble = Some(format!("{e:#}"));
                }
                Err(mut e) => {
                    // A push that is not settled holds up every ask.
                    let waits = journal.outstanding() && !lease_lost(&e);
                    if waits {
                        if let Ok(now) = remotes.identity().await {
                            e = journal.stuck(&e, &now).into();
                        }
                        let told = self.tell_all(
                            journal,
                            &mut lane.stale,
                            &lane.words,
                            lane.batch,
                            &asks,
                            &e,
                        );
                        if let Err(untold) = told.await {
                            let why = redact(&untold.to_string());
                            tracing::warn!(repo = lane.repo, %why, "status not sent");
                        }
                    }
                    self.let_go(&lane.repo, &mut slot).await;
                    drop(slot);
                    let own = Own {
                        train_tip: lane.train_tip.as_deref(),
                        sent: &lane.sent,
                    };
                    // It can take long. A head pushed meanwhile is noted all the
                    // same, or its evidence would not count afterwards.
                    if waits
                        && let Err(unseen) = self
                            .see(
                                &mut lane.visits,
                                &lane.repo,
                                remotes,
                                &asks,
                                own,
                                &mut BTreeSet::new(),
                                &BTreeSet::new(),
                                None,
                            )
                            .await
                    {
                        let why = redact(&format!("{unseen:#}"));
                        tracing::warn!(repo = lane.repo, %why, "visits not known");
                    }
                    // A person can land by hand because of this very push.
                    if waits && let Err(unread) = self.by_hand(&lane.repo, remotes, file).await {
                        let merge = format!("{UNRECORDED}: {unread:#}");
                        e = anyhow::Error::msg(beside(&format!("{e:#}"), &merge));
                    }
                    return Err(e);
                }
            }
            // Before any new attempt: no push of an earlier holder can still
            // arrive. A forge without a receiver keeps its refs.
            if !asks.is_empty() && !(slot.fenced && lane.mark.is_some()) {
                // Known before a mark and a status of each round are spent on it.
                let stuck = match &slot.journal {
                    Some(journal) => journal.blocks(remotes).await,
                    None => None,
                };
                lane.stuck = stuck.as_ref().map(Stuck::to_string);
                let mark = match stuck {
                    Some(stuck) => Err(stuck.into()),
                    None => remotes.advance_mark().await,
                };
                match mark {
                    Ok(mark) => {
                        lane.mark = Some(mark);
                        slot.fenced = true;
                    }
                    // No attempt without a fence: see `consider`.
                    Err(e) => {
                        lane.mark = None;
                        trouble.get_or_insert(match &lane.stuck {
                            Some(stuck) => stuck.clone(),
                            None => format!("no new mark on the forge: {e:#}"),
                        });
                    }
                }
            }
            let stated = slot.journal.as_ref().and_then(Journal::stated);
            let pinned_gate = slot.journal.as_ref().and_then(Journal::train_gate).cloned();
            (asks, refusing, stated, pinned_gate, stop)
        };
        // The landing is stated by now, and a drop can be taken meanwhile.
        if let Some(done) = stated.filter(|(merge, _)| lane.mirrored.as_ref() != Some(merge)) {
            lane.owed = Some(done);
        }
        let mut behind = None;
        if let Some((merge, primary)) = lane.owed.clone() {
            let brought = remotes.mirror_main(&merge, &primary).await;
            match brought {
                Ok(()) => (lane.owed, lane.mirrored) = (None, Some(merge)),
                Err(e) => {
                    behind = Some(format!("the second host lacks the last landing: {e:#}"));
                }
            }
        }
        lane.ahead_stop = stop;
        Ok(Prepared {
            asks,
            refusing,
            pinned_gate,
            trouble,
            behind,
        })
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn round_train<'f>(
        &'f self,
        lane: &'f mut Lane,
        r: &'f Repo,
        s: &'f Settings,
        asks: &'f mut Vec<(LandAsk, (usize, usize))>,
        conflicts: &'f mut BTreeSet<u64>,
        refused_visits: &'f mut BTreeSet<u64>,
        pinned_gate: Option<&'f TrainGate>,
        pinned_pulls: Option<&'f BTreeSet<u64>>,
        live: bool,
        more: bool,
        behind: Option<String>,
    ) -> futures::future::BoxFuture<'f, Result<(bool, Option<String>)>> {
        Box::pin(self.round_train_inner(
            lane,
            r,
            s,
            asks,
            conflicts,
            refused_visits,
            pinned_gate,
            pinned_pulls,
            live,
            more,
            behind,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn round_train_inner(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        asks: &mut Vec<(LandAsk, (usize, usize))>,
        conflicts: &mut BTreeSet<u64>,
        refused_visits: &mut BTreeSet<u64>,
        pinned_gate: Option<&TrainGate>,
        pinned_pulls: Option<&BTreeSet<u64>>,
        live: bool,
        more: bool,
        behind: Option<String>,
    ) -> Result<(bool, Option<String>)> {
        // Set the deletion fence before a train can reuse a staged ref.
        self.bases(lane, r, 1).await?;
        if live {
            lane.train = Some(train::Train::live(lane.batch));
        }
        let formation = pinned_gate
            .filter(|_| !lane.flow_destination)
            .map_or(train::Formation::All, train::Formation::Pinned);
        let form = self.form_train(lane, r, s, asks, refused_visits, formation);
        let mut result = form.await;
        // Once the pinned gate has had its decision, waiting work can
        // receive its usual visit checks and train statuses.
        if result.is_ok()
            && let Some(pinned) = pinned_pulls
            && lane
                .train
                .as_ref()
                .is_some_and(train::Train::can_judge_later)
        {
            let scope = |pr| !pinned.contains(&pr);
            result = self.check_main(lane, r, s, asks, conflicts, scope).await;
            let remotes = lane.remotes.as_ref().context("no Git remotes")?;
            let own = Own {
                train_tip: lane.train_tip.as_deref(),
                sent: &lane.sent,
            };
            if result.is_ok() {
                result = self
                    .see(
                        &mut lane.visits,
                        &lane.repo,
                        remotes,
                        asks,
                        own,
                        refused_visits,
                        conflicts,
                        None,
                    )
                    .await;
            }
            if result.is_ok() && asks.iter().any(|(ask, _)| !pinned.contains(&ask.pr)) {
                lane.train.as_mut().expect("train").start_formation();
                let form =
                    self.form_train(lane, r, s, asks, refused_visits, train::Formation::Later);
                result = form.await;
            }
        }
        let alarm = lane.train.as_mut().and_then(|t| t.alarm.take());
        let held = lane.train.as_mut().and_then(|t| t.held.take());
        let again = live && lane.train.take().is_some_and(|t| t.passed || t.again);
        result?;
        if live && !again {
            self.save_held(&lane.repo, r, s, held).await?;
        }
        let trouble = match (alarm, behind) {
            (Some(why), Some(behind)) => Some(beside(&why, &behind)),
            (why, behind) => why.or(behind),
        };
        Ok((again || more || lane.unread, trouble))
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn round_individual<'f>(
        &'f self,
        lane: &'f mut Lane,
        r: &'f Repo,
        s: &'f Settings,
        asks: Vec<(LandAsk, (usize, usize))>,
        more: bool,
        trouble: Option<String>,
        unseen: Result<()>,
        behind: Option<String>,
        unrecorded: Option<String>,
    ) -> futures::future::BoxFuture<'f, Result<(bool, Option<String>)>> {
        Box::pin(
            self.round_individual_inner(
                lane, r, s, asks, more, trouble, unseen, behind, unrecorded,
            ),
        )
    }

    #[allow(clippy::too_many_arguments)]
    async fn round_individual_inner(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        asks: Vec<(LandAsk, (usize, usize))>,
        more: bool,
        mut trouble: Option<String>,
        unseen: Result<()>,
        behind: Option<String>,
        unrecorded: Option<String>,
    ) -> Result<(bool, Option<String>)> {
        self.bases(lane, r, s.figures.stack_ahead).await?;
        self.flush_pending_gates(lane, r, s).await?;
        let asks = self.in_order(lane, r, s, asks).await?;
        lane.stack = Stack::new(s.figures.stack_ahead);
        lane.stack_libs_main = None;
        let prs = asks
            .iter()
            .map(|(ask, _)| (ask.request.clone(), ask.pr))
            .collect();
        let mut ahead = Ahead {
            eligible: BTreeMap::new(),
            left: s.figures.gates_ahead,
            prs,
            wide_active: BTreeMap::new(),
            wide_begun: BTreeSet::new(),
            wide_seen: BTreeSet::new(),
            wide_assumed: BTreeSet::new(),
            wide_recheck: false,
            open: Vec::new(),
        };
        for (ask, place) in &asks {
            self.keep_lease(&lane.repo, r, s).await?;
            match Box::pin(self.consider(lane, r, s, ask, *place, &mut ahead)).await {
                Ok(Next::Waits) => {}
                Ok(Next::Again) => return Ok((true, None)),
                Err(e) => {
                    lane.refused_push |= e.is::<crate::journal::PushRefused>();
                    trouble.get_or_insert(format!("{}#{}: {e:#}", ask.repo, ask.pr));
                }
            }
        }
        let wide_begun = ahead.wide_begun.len();
        match Box::pin(self.ask_gates(lane, r, s, ahead.open, wide_begun)).await {
            // Each status is to name the build that was asked for.
            Ok(true) => return Ok((true, None)),
            Ok(false) => {}
            Err(e) => {
                trouble.get_or_insert(format!("{e:#}"));
            }
        }
        Ok(self.finish_round(
            lane,
            false,
            more || ahead.wide_recheck,
            trouble,
            unseen,
            behind,
            unrecorded,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn finish_round(
        &self,
        lane: &Lane,
        again: bool,
        more: bool,
        trouble: Option<String>,
        unseen: Result<()>,
        behind: Option<String>,
        unrecorded: Option<String>,
    ) -> (bool, Option<String>) {
        let trouble = trouble.or(unseen.err().map(|e| format!("{e:#}")));
        let trouble = trouble.or(behind);
        // It can stay for long, so it stands beside the trouble of an ask and hides none.
        let trouble = match (trouble, unrecorded) {
            (Some(why), Some(merge)) => Some(beside(&why, &merge)),
            (why, merge) => why.or(merge),
        };
        // The asks wait for it, whatever else is wrong. Each round reads on, so this ends.
        if again || lane.unread {
            self.note(&lane.repo, lane.with_stop(trouble.clone()));
            return (true, trouble);
        }
        // After an error the rest is read at the next look.
        let more = more && trouble.is_none();
        if more {
            // `keep` runs the next round at once and does not say that this one was well.
            self.note(&lane.repo, lane.with_stop(None));
        }
        (more, trouble)
    }

    /// Bring the staged merges of the saved gates into the workspace, and delete each on the
    /// forge that no gate names. One that stays is tried again at the next look, and holds
    /// nothing up. With `most` 0 there is nothing more to read once none is left.
    ///
    /// Under a new lease the fence moves before anything else, and the lease is confirmed
    /// after that. So no earlier holder can delete what is listed or pushed from then on.
    pub(super) async fn bases(&self, lane: &mut Lane, r: &Repo, most: u32) -> Result<()> {
        let remotes = lane.remotes.as_ref().context("no Git remotes")?;
        let staged = lane.gates.iter().filter(|row| row.is_staged());
        let named: BTreeSet<_> = staged.map(|row| row.main.as_str()).collect();
        for base in &named {
            remotes.fetch_ahead(base).await?;
        }
        let unused = most == 0 && named.is_empty();
        if unused && lane.kept.as_ref().is_some_and(BTreeSet::is_empty) {
            return Ok(());
        }
        // Not known until it is read again.
        lane.kept = None;
        let warn = |e: anyhow::Error| {
            let why = redact(&format!("{e:#}"));
            tracing::warn!(repo = lane.repo, %why, "the staged merges on the forge are not in order");
        };
        if unused {
            match remotes.kept_ahead().await {
                Ok(kept) if !kept.is_empty() => {}
                Ok(none) => {
                    lane.kept = Some(none);
                    return Ok(());
                }
                Err(e) => {
                    warn(e);
                    return Ok(());
                }
            }
        }
        let mut slot = r.slot.lock().await;
        let slot = &mut *slot;
        let mut fence = match slot.held_fence() {
            Some(fence) => fence.to_owned(),
            None => match self.move_fence(&lane.repo, slot, remotes).await? {
                Ok(fence) => fence,
                Err(e) => {
                    warn(e);
                    return Ok(());
                }
            },
        };
        let mut kept = match remotes.kept_ahead().await {
            Ok(kept) => kept,
            Err(e) => {
                warn(e);
                return Ok(());
            }
        };
        let gates = slot
            .journal
            .as_ref()
            .map(Journal::gates)
            .unwrap_or_default();
        let over = |base: &&String| {
            if slot
                .journal
                .as_ref()
                .and_then(Journal::train_gate)
                .is_some_and(|g| g.tip().merge == **base)
            {
                return false;
            }
            if slot.journal.as_ref().is_some_and(|j| {
                j.ahead()
                    .rows
                    .iter()
                    .any(|p| p.member.staged.merge == **base)
            }) {
                return false;
            }
            let mut staged = gates.iter().filter(|row| row.is_staged());
            !staged.any(|row| row.main == **base)
        };
        let over: Vec<_> = kept.iter().filter(over).cloned().collect();
        let mut failed = false;
        for base in &over {
            // Not known until the push has ended, also if this look is given up meanwhile.
            slot.fence = None;
            match remotes.drop_ahead(base, &fence).await {
                Ok(next) => {
                    slot.hold_fence(&next);
                    fence = next;
                    kept.remove(base);
                }
                // The gates of this look need the fence, whatever became of the deletion.
                Err(e) => {
                    warn(e);
                    failed = true;
                    match self.move_fence(&lane.repo, slot, remotes).await? {
                        Ok(next) => fence = next,
                        Err(e) => {
                            warn(e);
                            return Ok(());
                        }
                    }
                }
            }
        }
        if failed {
            // One can be gone all the same. No earlier push deletes any more.
            kept = match remotes.kept_ahead().await {
                Ok(kept) => kept,
                Err(e) => {
                    warn(e);
                    return Ok(());
                }
            };
        }
        lane.kept = Some(kept);
        Ok(())
    }

    /// Move the fence of the staged bases, and confirm the lease after that. The outer error
    /// is a lost lease, the inner one says why the fence is not known to have moved.
    pub(super) async fn move_fence(
        &self,
        repo: &str,
        slot: &mut Slot,
        remotes: &Remotes,
    ) -> Result<Result<String>> {
        slot.fence = None;
        let Some(journal) = slot.journal.as_mut() else {
            return Ok(Err(anyhow::anyhow!("no lease")));
        };
        let fence = match remotes.fence_ahead().await {
            Ok(fence) => fence,
            Err(e) => return Ok(Err(e)),
        };
        if let Err(e) = journal.refresh().await {
            self.let_go(repo, slot).await;
            return Err(e);
        }
        slot.hold_fence(&fence);
        Ok(Ok(fence))
    }

    /// The asks in the order in which they are to land ([stack::order]).
    pub(super) async fn in_order(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        asks: Vec<(LandAsk, (usize, usize))>,
    ) -> Result<Vec<(LandAsk, (usize, usize))>> {
        if s.figures.stack_ahead == 0 || asks.len() < 2 {
            return Ok(asks);
        }
        let can_reconcile = landing_file(s).ok().is_some_and(|file| {
            let rows = plan::rows(&file, &lane.repo);
            plan::whole(rows)
                || rows.get(plan::KIT).is_some()
                || rows.get(plan::CONTRACTS).is_some()
        });
        if lane.gates.is_empty() && !can_reconcile {
            return Ok(asks);
        }
        let main = {
            let remotes = lane.remotes.as_ref().context("no Git remotes")?;
            let (ws, forge) = (&remotes.ws, &remotes.forge);
            let main = ws.fetch_ref_history(forge, MAIN, "refs/hgl/main").await?;
            let main = main.context("main is absent")?;
            // After a restart no look has told yet. An ask whose change cannot be read holds up
            // no other here: its own look says why.
            for (ask, _) in &asks {
                if !lane.changes.contains_key(&ask.request)
                    && let Ok(change) = changed(remotes, s, ask, &main).await
                {
                    lane.changes.insert(ask.request.clone(), change);
                }
            }
            main
        };
        Box::pin(self.reconcile_gates(lane, r, s, &asks, &main)).await?;
        if lane.gates.is_empty() {
            return Ok(asks);
        }
        let remotes = lane.remotes.as_ref().context("no Git remotes")?;
        let ws = &remotes.ws;
        let requests: Vec<_> = asks.iter().map(|(ask, _)| ask.request.as_str()).collect();
        let mut live = BTreeSet::new();
        for request in &requests {
            let mut counts = lane.under_way(request);
            for row in lane.gates.iter().filter(|row| row.request == *request) {
                // What it would be asked for on now: `main` with those under it that are
                // still to land. One that landed is in `main`.
                let open = |on: &String| asks.iter().find(|(ask, _)| ask.request == *on);
                let under = row.on.iter().filter_map(open);
                let under: Vec<_> = under.map(|(a, _)| (a.pr, a.head.as_str())).collect();
                counts = counts
                    && match remotes.stacked(&main, &under).await {
                        Ok(Ok(bases)) => {
                            let now = bases.last().expect("main");
                            same_inputs(ws, &row.unit, &row.main, now).await
                        }
                        // It conflicts, or its base is gone.
                        _ => false,
                    };
            }
            if counts {
                live.insert((*request).to_owned());
            }
        }
        let lib_users = crate::libs::read_users_for_past(ws, &[&main]).await;
        let order = stack::order_with(&requests, &lane.gates, &live, &lane.changes, &lib_users);
        Ok(order.into_iter().map(|at| asks[at].clone()).collect())
    }

    /// Record what a person merged on a served repository (#4328). `true`: there is
    /// more to read. Without the settings its units are not known, so it waits. A
    /// repository that they no longer name is not served.
    pub(super) async fn by_hand(
        &self,
        repo: &str,
        remotes: &Remotes,
        file: &Result<Value>,
    ) -> Result<bool> {
        let Ok(file) = file else { return Ok(false) };
        if !file["github"]["gate"][repo].is_object() {
            return Ok(false);
        }
        // No override lands between the look at `main` and the record that names it.
        let r = self.repo(repo);
        let _slot = r.slot.lock().await;
        let (hub, by) = (self.hub.as_ref(), follow::By::Owner);
        let look = follow::look(hub, remotes, file, repo, by, &self.mended);
        Box::pin(look).await
    }

    /// Asks that only wait can take longer than the lease, one after another.
    pub(super) async fn keep_lease(&self, repo: &str, r: &Repo, s: &Settings) -> Result<()> {
        let mut slot = r.slot.lock().await;
        let slot = &mut *slot;
        let Some(journal) = slot.journal.as_mut() else {
            return Ok(());
        };
        let share = (slot.lease_seconds / s.figures.lease_refreshes).max(1);
        let left = journal.until() - self.now();
        if left > seconds(slot.lease_seconds.saturating_sub(share)) {
            return Ok(());
        }
        if let Err(e) = journal.refresh().await {
            self.let_go(repo, slot).await;
            return Err(e);
        }
        Ok(())
    }

    /// An identity probe skips Forge's repository lookup. A successful PR
    /// question on this same receiver proves that it can bind the base.
    pub(super) async fn confirms_base(
        remotes: &Remotes,
        receiver: &str,
        missing: u64,
        asks: &[(LandAsk, (usize, usize))],
    ) -> Result<bool> {
        for (ask, _) in asks {
            let pr = ask.pr;
            if pr == missing {
                continue;
            }
            match remotes.ask(Some((pr, &[]))).await {
                Ok(answer) => return Ok(answer.receiver == receiver),
                Err(e) => {
                    let Some(no) = e.downcast_ref::<NoAnswer>() else {
                        return Err(e);
                    };
                    if !no.lasts(pr) && !no.missing_repository() {
                        return Err(e);
                    }
                }
            }
        }
        Ok(false)
    }
}

// Serialize admission in FIFO order, including immediate retries. The next
// waiter wakes on either a release or a live change of the limit.
#[derive(Default)]
struct Rounds {
    queue: Mutex<()>,
    used: watch::Sender<u32>,
}

struct Permit<'a>(&'a Rounds);

impl Rounds {
    async fn enter(&self, settings: &Live) -> Permit<'_> {
        let _turn = self.queue.lock().await;
        let mut used = self.used.subscribe();
        loop {
            let max = settings.current().figures.repository_rounds;
            // Only the front waiter can increment. Drops can only free places.
            if *used.borrow_and_update() < max {
                self.used.send_modify(|count| *count += 1);
                return Permit(self);
            }
            tokio::select! {
                changed = used.changed() => changed.expect("sender held"),
                () = settings.more_rounds() => {}
            }
        }
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.0.used.send_modify(|count| *count -= 1);
    }
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn admission_reads_the_live_limit_even_between_discovery_passes() -> Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    let set = |limit| {
        std::fs::write(
            file.path(),
            format!(
                "[lander]\nlanding='landing.toml'\nfull_name='Acme/{{repo}}'\n\
         hub={{url='nats://hub',credential='seed'}}\nforge={{url='https://forge/{{repo}}.git'}}\n\
         mirror={{url='https://second/{{repo}}.git'}}\n[lander.figures]\nrepository_rounds={limit}\n"
            ),
        )
    };
    set(4)?;
    let settings = Live::open(file.path())?;
    let rounds = Rounds::default();
    let first = rounds.enter(&settings).await;
    let second = rounds.enter(&settings).await;
    set(1)?;
    let mut third = std::pin::pin!(rounds.enter(&settings));
    let mut fourth = std::pin::pin!(rounds.enter(&settings));
    assert!(futures::poll!(&mut third).is_pending());
    assert!(futures::poll!(&mut fourth).is_pending());
    drop(first);
    assert!(futures::poll!(&mut third).is_pending());
    set(2)?;
    // Health can observe an increase while the first waiter is asleep.
    assert!(settings.shown().0.contains("repository_rounds 2"));
    let third = third.await;
    assert!(futures::poll!(&mut fourth).is_pending());
    // A rules refresh can be the first reader of a host edit too.
    let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    set(3)?;
    settings.refresh_rules(&hub.connect("lander")).await?;
    drop(fourth.await);
    drop(second);
    drop(third);
    Ok(())
}
