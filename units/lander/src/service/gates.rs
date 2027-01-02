use super::*;

#[derive(Default)]
pub(super) struct GateDelay {
    pub(super) landing: Option<(String, Time)>,
    pub(super) waiting: bool,
    pub(super) last_ms: Option<i64>,
}

pub(super) type GateDelays = std::sync::Mutex<BTreeMap<String, GateDelay>>;

pub(super) async fn request_gate(
    hub: &dyn Hub,
    delays: &GateDelays,
    request: Draft,
    until: Time,
) -> hub::Result<Answer> {
    let timing = request.body["repo"].as_str().and_then(|repo| {
        let delays = delays.lock().expect("gate delays");
        let delay = delays.get(repo).filter(|d| d.waiting)?;
        let (nonce, _) = delay.landing.as_ref()?;
        Some((repo.to_owned(), nonce.clone(), hub.clock().now()))
    });
    let answer = hub.request(request, until).await?;
    // Both a reply and NoAnswer confirm dispatch. A hub error does not.
    if let Some((repo, nonce, sent)) = timing
        && let Some(delay) = delays.lock().expect("gate delays").get_mut(&repo)
    {
        delay.requested(&nonce, sent);
    }
    Ok(answer)
}

impl Lander {
    /// Retry gate rows whose post-dispatch journal write failed in an earlier round,
    /// before `in_order` reads `lane.gates`.
    pub(super) async fn flush_pending_gates(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
    ) -> Result<()> {
        while let Some(gates) = lane.pending_gates.first().cloned() {
            self.record_dispatched_gates(lane, r, s, &gates).await?;
            lane.pending_gates.remove(0);
        }
        Ok(())
    }

    pub(super) async fn recorded_for_ask(
        &self,
        lane: &Lane,
        ask: &LandAsk,
    ) -> Result<BTreeSet<String>> {
        let stamp = plan::ask_stamp(ask);
        if let Some(ids) = lane.gate_records.lock().expect("recorded").get(&stamp) {
            return Ok(ids.clone());
        }
        let hub = self.hub.as_ref();
        let ids = self.cancellations.recorded_for(hub, ask).await?;
        lane.gate_records
            .lock()
            .expect("recorded")
            .insert(stamp, ids.clone());
        Ok(ids)
    }

    /// Before `stack::order`, restore or promote `AskedOn` rows for any fresh ask that already
    /// has recorded or built work on `main`, in whichever life of its task (after a stop between
    /// builder acceptance and `record_dispatched_gates`, or after delayed builder admission).
    pub(super) async fn reconcile_gates(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        asks: &[(LandAsk, (usize, usize))],
        main: &str,
    ) -> Result<()> {
        let Ok(file) = landing_file(s) else {
            return Ok(());
        };
        let rows = plan::rows(&file, &lane.repo);
        let repository_only = plan::whole(rows);
        let mut main_tree: Option<(BTreeSet<String>, BTreeSet<String>)> = None;
        let mut started_rows = Vec::new();
        for (ask, _) in asks {
            let Some(change) = lane.changes.get(&ask.request) else {
                continue;
            };
            if !plan::is_area(&change.unit) && !repository_only {
                continue;
            }
            if lane
                .gates
                .iter()
                .any(|row| row.request == ask.request && row.main == main && !row.pending)
            {
                continue;
            }
            let (units, libs) = if change.unit == plan::KIT {
                if main_tree.is_none() {
                    let Some(remotes) = &lane.remotes else {
                        continue;
                    };
                    let units = match remotes.ws.unit_manifests(main, "units/ in main", &[]).await {
                        Ok(dirs) => dirs.into_keys().collect(),
                        Err(e) if e.is::<Unmet>() => continue,
                        Err(e) => return Err(e),
                    };
                    let libs = match remotes.ws.lib_manifests(main, "libs/ in main", &[]).await {
                        Ok(dirs) => dirs.into_keys().collect(),
                        Err(e) if e.is::<Unmet>() => continue,
                        Err(e) => return Err(e),
                    };
                    main_tree = Some((units, libs));
                }
                let (units, libs) = main_tree.as_ref().expect("loaded");
                (units, libs)
            } else {
                static EMPTY: BTreeSet<String> = BTreeSet::new();
                (&EMPTY, &EMPTY)
            };
            let targets = admission_targets(&change.unit, rows, units, libs);
            if targets.is_empty() {
                continue;
            }
            let target = Target {
                repo: &ask.repo,
                issue: ask.task(),
                pr: ask.pr,
                head: &ask.head,
                main,
            };
            let (mut view, made) = {
                let mut history = self.evidence.read();
                let view = history
                    .view_past(target, Default::default(), None, None)
                    .await?;
                (view, history.made())
            };
            let seen = self.visits(&mut lane.visits, &lane.repo).await?;
            let moved = seen.move_bound(ask.pr, made);
            let visit = seen.timed_visit(ask.pr, made).map(str::to_owned);
            let observed = seen.after(ask.pr, made).unwrap_or(0);
            if moved.is_some() {
                view.restore_visit_times(self.hub.as_ref(), made).await?;
            }
            let Ok(originals) = complete_originals(&view.events, &view.passed) else {
                continue;
            };
            let Ok((tier, _)) = crate::tier::bound(target, &originals) else {
                continue;
            };
            let cutoff =
                crate::evidence::VisitCutoff::for_visit(tier.after, observed, false, moved);
            let visit_after = cutoff.request_after(&originals);
            let mut started = false;
            let hub = self.hub.as_ref();
            let recorded_ids = self.recorded_for_ask(lane, ask).await?;
            let known = (originals.as_slice(), &recorded_ids);
            let life = lane.lives.get(&ask.request).copied();
            let key = plan::request_visit(visit_after, visit.as_deref());
            for (unit, platform) in &targets {
                let pair = (unit.as_str(), platform.as_str());
                if plan::started_on(
                    hub,
                    known,
                    ask,
                    main,
                    pair,
                    (visit_after, cutoff.timed_bound(), visit.as_deref()),
                    life,
                )
                .await?
                    || plan::begun_in_another_life(
                        hub,
                        &recorded_ids,
                        ask,
                        main,
                        pair,
                        (&key, life),
                    )
                    .await?
                {
                    started = true;
                    break;
                }
            }
            if started {
                lane.untaken.remove(&ask.request);
                lane.wide_idle.remove(&ask.request);
                for (unit, platform) in targets {
                    started_rows.push(AskedOn {
                        request: ask.request.clone(),
                        unit,
                        platform,
                        main: main.to_owned(),
                        on: Vec::new(),
                        pending: false,
                    });
                }
            }
        }
        if !started_rows.is_empty() {
            self.record_dispatched_gates(lane, r, s, &started_rows)
                .await?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn decision_gate<'a>(
        s: &'a Settings,
        asked: Result<&'a Asked, &'a str>,
        view: &'a View,
        scope: &'a [&'a str],
        full_repo: &'a str,
        unit: &'a str,
        rows: &'a Value,
        work: &'a Works,
        hold_labels: &'a (dyn Fn() -> Vec<String> + Sync),
        news: &'a (dyn Fn() -> bool + Sync),
        held: &'a (dyn Fn() -> BoxFuture<'a, Result<()>> + Sync),
    ) -> Gate<'a> {
        Gate {
            write_v5: s.write_v5,
            write_scoped: s.write_scoped,
            write_v9: &s.write_v9_repositories,
            asked,
            events: &view.events,
            passed: &view.passed,
            settings: &s.landing,
            scope,
            full_repo,
            issues: &view.issues,
            risk_wait: seconds(s.figures.risk_seconds),
            hold_labels,
            wait_labels: &s.wait_labels,
            started: false,
            limits: s.figures.review(),
            unit,
            rows: Some(rows),
            checks: s.checks.as_deref(),
            work,
            revoked: &|_, _| false,
            news,
            held,
        }
    }

    /// The gate of a change that depends on asks ahead, which `gate` is on the staged main.
    /// An exact pass can cover the stack. A failure can be the fault of one below.
    pub(super) async fn gate_above(
        &self,
        ws: &GitWorkspace,
        gate: plan::Gate<'_>,
        above: &Above,
        (own, sent): (&[AskedOn], &[SentGate]),
        j: &mut Judged,
    ) -> Result<()> {
        j.on_top = true;
        let planned = match above {
            Above::On(planned) => planned,
            Above::Waits { why, stands } => {
                j.stands = *stands;
                anyhow::bail!("{why}");
            }
        };
        let (staged, names) = (&planned.staged, &planned.names);
        let is_lib = plan::is_unit(gate.unit)
            && ws
                .lib_manifests(&staged.merge, "libs/ in the merge", &[])
                .await?
                .contains_key(gate.unit);
        let file = plan::tests_file_in(
            &gate.ask.repo,
            gate.unit,
            is_lib,
            &staged.main,
            &staged.merge,
        );
        let recipe = ws.texts(&[file]).await?.pop().flatten();
        let recipe = recipe.with_context(|| format!("missing tests.toml on top of {names}"))?;
        let past = Past::new(ws, staged, gate.unit, own);
        let gate = plan::Gate {
            staged,
            test_recipe: plan::recipe_rev(recipe.as_bytes()),
            past: Some(&past),
            ..gate
        };
        let (mut waits, mut failed, mut stop) = (Vec::new(), false, false);
        let settings = self.settings.for_repo(&gate.ask.repo);
        let more = format!(" on top of {names}");
        let mut exact = 0;
        for platform in &planned.platforms {
            waits.push(match gate.state(self.hub.as_ref(), platform).await {
                Ok(State::Pass(work)) => {
                    j.begun = true;
                    if work.base.is_none()
                        && own.iter().any(|row| {
                            row.is_of(&gate.ask.request, gate.unit, platform)
                                && row.main == staged.main
                                && j.base.as_ref().is_some_and(|(_, on)| *on == row.on)
                        })
                    {
                        exact += 1;
                    }
                    format!("{platform}: passed on top of {names}, and waits for that to land")
                }
                Ok(State::Open(_) | State::Held(_)) if planned.over.is_some() => {
                    planned.over.clone().unwrap_or_default()
                }
                Ok(state) => {
                    let said = j.note((gate.unit, platform), platform, state, &more);
                    said.unwrap_or_default()
                }
                Err(e) if plan::is_end(&e) => {
                    failed = true;
                    if e.downcast_ref::<Unmet>().is_some_and(Unmet::gate_failed) {
                        if settings.gate.stop_on_failure {
                            j.open.clear();
                        }
                        stop |= self
                            .cancellations
                            .failed(&self.hub, (&gate, sent), platform, &settings, true)
                            .await?;
                    } else {
                        stop = true;
                    }
                    format!("{e}. That was on top of {names}, and counts once they have landed")
                }
                Err(e) => {
                    j.unplanned();
                    return Err(e);
                }
            });
        }
        if stop {
            // Nothing more is asked for on this base.
            j.gating = j.running;
            j.open.clear();
            j.held = None;
        }
        if exact > 0 && exact == planned.platforms.len() {
            j.passed_stack = Some(staged.clone());
        }
        j.stands = !failed;
        anyhow::bail!(waits.join("; "))
    }

    /// The pass of each target on each platform into `work`, and what is still
    /// to ask for.
    #[inline(never)]
    pub(super) fn gate<'f>(
        &'f self,
        lane: &'f Lane,
        ask: &'f LandAsk,
        asked: Result<&'f Asked, &'f str>,
        view: &'f View,
        on: (&'f Staged, &'f Past<'f>, Option<&'f Above>),
        j: &'f mut Judged,
    ) -> futures::future::BoxFuture<'f, Result<()>> {
        Box::pin(self.gate_inner(lane, ask, asked, view, on, j))
    }

    async fn gate_inner(
        &self,
        lane: &Lane,
        ask: &LandAsk,
        asked: Result<&Asked, &str>,
        view: &View,
        (staged, past, above): (&Staged, &Past<'_>, Option<&Above>),
        j: &mut Judged,
    ) -> Result<()> {
        let targets = j.targets.clone();
        let changed = targets.first().context("missing gate target")?;
        let target = Target {
            repo: &ask.repo,
            issue: ask.task(),
            pr: ask.pr,
            head: &ask.head,
            main: &staged.main,
        };
        let originals =
            complete_originals(&view.events, &view.passed).map_err(anyhow::Error::msg)?;
        let after = crate::tier::bound(target, &originals)?.0.after;
        let cutoff = Asked::cutoff(asked.ok(), after);
        let after = cutoff.request_after(&originals);
        let remotes = lane.remotes.as_ref().context("no Git remotes")?;
        // Area plans are trusted only on published main, never on a
        // preceding member's unlanded change of the builder.
        let main = j.main.as_deref().context("missing main")?;
        let libs = if targets.iter().any(|t| plan::is_unit(&t.unit)) {
            remotes
                .ws
                .lib_manifests(&staged.merge, "libs/ in the merge", &[])
                .await?
        } else {
            BTreeMap::new()
        };
        let files: Vec<_> = targets
            .iter()
            .map(|t| {
                plan::tests_file_in(
                    &ask.repo,
                    &t.unit,
                    libs.contains_key(&t.unit),
                    main,
                    &staged.merge,
                )
            })
            .collect();
        if lane.train.is_some() {
            j.after = after;
            j.moved = cutoff.timed_bound();
        }
        let recipes = remotes.ws.texts(&files).await?;
        // Without it no pass of a whole repository counts, so none is asked for.
        let change = match changed.unit.as_str() {
            plan::REPOSITORY => Some(Change::read(&remotes.ws, staged).await?),
            _ => None,
        };
        let required = |unit: &str, recipe: Option<String>| {
            recipe.with_context(|| match plan::is_area(unit) {
                true => format!("main has no reviewed plan of the tests of {unit}"),
                false => "missing tests.toml in the merge".into(),
            })
        };
        if lane.train.is_some() {
            for (target, recipe) in targets.iter().zip(recipes) {
                required(&target.unit, recipe)?;
            }
            j.after = after;
            j.moved = cutoff.timed_bound();
            j.stands = true;
            return Ok(());
        }
        // After a restart these alone tell which retry the builder took.
        let recorded_ids = self.recorded_for_ask(lane, ask).await?;
        let many = targets.len() > 1;
        let life = lane.lives.get(&ask.request).copied();
        let sent = lane.sent.as_slice();
        let (mut waits, mut whole) = (Vec::new(), true);
        let mut ended = None;
        let settings = self.settings.for_repo(&ask.repo);
        for (target, recipe) in targets.iter().zip(recipes) {
            let unit = target.unit.as_str();
            let recipe = required(unit, recipe)?;
            let gate = plan::Gate {
                ask,
                life,
                staged,
                unit,
                test_recipe: plan::recipe_rev(recipe.as_bytes()),
                change: change.as_ref(),
                originals: &originals,
                after,
                visit: asked
                    .ok()
                    .filter(|a| a.moved.is_some())
                    .map(|a| a.visit.as_str()),
                moved: cutoff.timed_bound(),
                asked: &lane.asked,
                past: Some(past),
                recorded: Some(&recorded_ids),
            };
            // Such a change has one target.
            if let Some(above) = above {
                // Such a pass lets it land now. While one before it holds it up it cannot,
                // and that one can void the pass: it is gated on top meanwhile, if it can be.
                let free = lane.stack.held_up(j.change.as_ref()).is_none();
                let mut works = Works::new();
                for platform in &target.platforms {
                    match gate.decided(self.hub.as_ref(), platform).await {
                        Ok(Some(work)) => {
                            works.insert((unit.to_owned(), platform.clone()), work);
                        }
                        Ok(None) => {}
                        // Nor does a failure end the ask then: that one can mend it.
                        Err(e) if !free && plan::is_end(&e) => {}
                        Err(e) => {
                            if e.downcast_ref::<Unmet>().is_some_and(Unmet::gate_failed) {
                                self.cancellations
                                    .failed(&self.hub, (&gate, sent), platform, &settings, false)
                                    .await?;
                            }
                            return Err(e);
                        }
                    }
                }
                let stands = match above {
                    Above::On(_) => free.then_some(true),
                    Above::Waits { stands, .. } => Some(*stands),
                };
                if works.len() == target.platforms.len()
                    && let Some(stands) = stands
                {
                    (j.work, j.stands) = (works, stands);
                    return Ok(());
                }
                let own = (past.own(), sent);
                return Box::pin(self.gate_above(&remotes.ws, gate, above, own, j)).await;
            }
            for platform in &target.platforms {
                let on = match many {
                    true => format!("{unit} {platform}"),
                    false => platform.clone(),
                };
                let past = || {
                    let past = gate.earlier(platform);
                    past.map_or(String::new(), |why| format!(" ({why})"))
                };
                let state = match gate.state(self.hub.as_ref(), platform).await {
                    Ok(state) => state,
                    Err(e) if plan::is_end(&e) => {
                        let failed = e.downcast_ref::<Unmet>().is_some_and(Unmet::gate_failed);
                        j.gate_failed |= failed;
                        let e = if many { of_target(unit, e) } else { e };
                        if failed && settings.gate.stop_on_failure {
                            j.unplanned();
                            self.cancellations
                                .failed(&self.hub, (&gate, sent), platform, &settings, false)
                                .await?;
                            return Err(e);
                        }
                        // A stopped sibling can be first on a replay. Keep looking
                        // for the actual failure. With both results requested,
                        // an outstanding sibling still gets its turn.
                        if failed || ended.is_none() {
                            ended = Some(e);
                        }
                        continue;
                    }
                    Err(e) if !many => {
                        j.unplanned();
                        return Err(e);
                    }
                    Err(e) => {
                        let e = of_target(unit, e);
                        // The other proofs are asked for and shown all the same.
                        waits.push(e.to_string());
                        whole = false;
                        continue;
                    }
                };
                // It has begun: neither the hours nor the figures of new gates hold it.
                if matches!(state, State::Open(_) | State::Held(_)) {
                    match gate
                        .begun_in_another_life(self.hub.as_ref(), platform)
                        .await
                    {
                        Ok(begun) => j.running |= begun,
                        Err(e) => {
                            j.unplanned();
                            return Err(e);
                        }
                    }
                }
                waits.extend(j.note((unit, platform), &on, state, &past()));
            }
        }
        if let Some(e) = ended {
            if settings.gate.stop_on_failure || !j.gating {
                j.unplanned();
                return Err(e);
            }
            waits.push(e.to_string());
            whole = false;
        }
        j.stands = whole;
        if many && !waits.is_empty() {
            // The status line can cut the list, never the count.
            let all: usize = targets.iter().map(|t| t.platforms.len()).sum();
            anyhow::bail!(
                "{} of {all} proofs missing: {}",
                waits.len(),
                waits.join("; ")
            );
        }
        ensure!(waits.is_empty(), "{}", waits.join("; "));
        Ok(())
    }

    /// Have the forge keep the staged merge that each of these requests names, planned now or
    /// saved before. A request whose base it does not take leaves at a later look, and the
    /// others go on.
    pub(super) async fn keep_bases(
        &self,
        lane: &mut Lane,
        open: &mut Vec<Asking>,
    ) -> Option<anyhow::Error> {
        let remotes = lane.remotes.as_ref()?;
        let (kept, mut trouble) = (lane.kept.get_or_insert_default(), None);
        for mut asking in std::mem::take(open) {
            for request in std::mem::take(&mut asking.requests) {
                let base = asking.staged(&request, &lane.gates).map(str::to_owned);
                if let Some(base) = base.filter(|base| !kept.contains(base)) {
                    if let Err(e) = remotes.keep_ahead(&base).await {
                        trouble.get_or_insert(e.context(asking.unkept()));
                        continue;
                    }
                    kept.insert(base);
                }
                asking.requests.push(request);
            }
            if !asking.requests.is_empty() {
                open.push(asking);
            }
        }
        trouble
    }

    /// Recheck fresh wide asks against live `[lander.wide]`, the clock and begun wide asks of
    /// this round before sending. Retries of already-begun wide gates stay.
    pub(super) fn filter_fresh_wide(
        &self,
        lane: &mut Lane,
        open: &mut Vec<Asking>,
        wide_begun: usize,
    ) -> bool {
        if !open.iter().any(|asking| asking.fresh_wide) {
            return false;
        }
        let wide = self.settings.for_repo(&lane.repo).wide;
        let mut room = match wide.allows(self.now()) {
            true => (wide.at_once as usize).saturating_sub(wide_begun),
            false => 0,
        };
        let mut dropped = false;
        open.retain(|asking| {
            if !asking.fresh_wide {
                return true;
            }
            if room > 0 {
                room -= 1;
                return true;
            }
            lane.wide_idle.insert(asking.ask.request.clone());
            dropped = true;
            false
        });
        dropped
    }

    /// `batch = 0` holds fresh gates while allowing work of begun gates to finish.
    pub(super) async fn filter_paused_batches(&self, repo: &str, open: &mut Vec<Asking>) -> bool {
        let s = self.settings.for_repo(repo);
        let held = open.iter().any(|a| a.fresh_repository)
            && Batch::read(self.hub.as_ref(), repo, s.figures.batch)
                .await
                .limit()
                == 0;
        let before = open.len();
        open.retain(|asking| {
            !s.train_repositories.contains(&asking.ask.repo) && (!asking.fresh_repository || !held)
        });
        before != open.len()
    }

    /// Send the gate requests of a round together, once the main of each gate that is not
    /// subject to live admission is saved. Fresh wide and repository-only gates are rechecked
    /// right before sending and recorded after dispatch. `true`: look again, as the builder
    /// took all of an ask, a fresh ask was held back, or no entry is left. The builder answers
    /// an unanswered request sent again under its own id. One it did not take is an error here, and goes again
    /// under another id after the wait ([plan::Told]).
    pub(super) async fn ask_gates(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        mut open: Vec<Asking>,
        mut wide_begun: usize,
    ) -> Result<bool> {
        let mut unkept = self.keep_bases(lane, &mut open).await;
        let mut dropped = self.filter_fresh_wide(lane, &mut open, wide_begun);
        dropped |= self.filter_paused_batches(&lane.repo, &mut open).await;
        if open.is_empty() {
            return unkept.map_or(Ok(dropped), Err);
        }
        let mut any_sent = false;
        let mut trouble = unkept.take();
        while !open.is_empty() {
            // Save each run of fresh asks before recording any later ask, so recovery keeps
            // dispatch order if the lander stops before recording the fresh ones.
            let split = match open.iter().position(Asking::fresh) {
                Some(first) => open[first..]
                    .iter()
                    .position(|asking| !asking.fresh())
                    .map_or(open.len(), |offset| first + offset),
                None => open.len(),
            };
            let rest = open.split_off(split);
            let mut batch = open;
            open = rest;
            if !self
                .save_gates(lane, r, s, &mut batch, &mut trouble)
                .await?
            {
                if !any_sent && open.is_empty() {
                    return trouble.map_or(Ok(true), Err);
                }
                dropped = true;
                continue;
            }
            // The fresh asks have no journal rows yet, so dropping them takes no further write.
            dropped |= self.filter_fresh_wide(lane, &mut batch, wide_begun);
            dropped |= self.filter_paused_batches(&lane.repo, &mut batch).await;
            if batch.is_empty() {
                continue;
            }
            let mut pairs = Vec::with_capacity(batch.len());
            for asking in batch {
                let fresh_rows = if asking.fresh() {
                    let (ask, base) = (&asking.ask, asking.base.as_ref());
                    let mut rows = Vec::with_capacity(asking.requests.len());
                    for request in &asking.requests {
                        rows.push(plan::asked_on(ask, request, &lane.gates, base)?);
                    }
                    rows
                } else {
                    Vec::new()
                };
                pairs.push((asking, fresh_rows));
            }
            let until =
                hgl_ai_kit::clock::whole_second_up(self.now() + seconds(s.figures.ask_seconds));
            let answers = join_all(pairs.into_iter().map(|(asking, fresh_rows)| async move {
                let each = asking.requests.into_iter().map(|request| async move {
                    let text = |key: &str| request.body[key].as_str().map(str::to_owned);
                    let (build, base) = (text("id"), text("base"));
                    (build, base, self.send(s, request, until).await)
                });
                (
                    asking.ask,
                    asking.held,
                    asking.fresh_wide,
                    fresh_rows,
                    join_all(each).await,
                )
            }));
            let mut dispatched = Vec::new();
            let mut started_count = 0usize;
            let mut uncertain = false;
            for (ask, held, fresh_wide, fresh_rows, answers) in answers.await {
                let fresh = !fresh_rows.is_empty();
                let mut failed = None;
                let mut accepted = false;
                let mut timed_out = false;
                let mut untaken = false;
                for (build, base, answer) in answers {
                    let mut took = false;
                    match answer {
                        Ok((id, told)) => {
                            let why = match &told {
                                Told::Accepted => {
                                    took = true;
                                    None
                                }
                                Told::Late { .. } => Some(plan::LATE.to_owned()),
                                Told::Refused { why, .. } => Some(why.clone()),
                            };
                            if why.is_some() {
                                untaken = true;
                                failed = not_taken(why).err();
                            }
                            lane.asked.insert(id, (ask.request.clone(), told));
                        }
                        Err(e) => {
                            let recorded = match build.as_deref() {
                                Some(id) => plan::recorded(self.hub.as_ref(), id).await,
                                None => Ok(false),
                            };
                            match recorded {
                                Ok(true) => took = true,
                                Ok(false) => {
                                    untaken = true;
                                    if fresh {
                                        timed_out = true;
                                    }
                                }
                                Err(check_err) => {
                                    untaken = true;
                                    if fresh {
                                        uncertain = true;
                                    }
                                    let where_ = format!("{}#{}", ask.repo, ask.pr);
                                    trouble.get_or_insert(check_err.context(where_));
                                }
                            }
                            failed = Some(e);
                        }
                    }
                    if let Some(base) = base.filter(|_| took) {
                        accepted = true;
                        lane.taken.insert((ask.request.clone(), base));
                    }
                }
                if accepted {
                    lane.wide_idle.remove(&ask.request);
                }
                if accepted && fresh {
                    dispatched.extend(fresh_rows);
                    started_count += usize::from(fresh_wide);
                } else if timed_out && fresh {
                    dispatched.extend(fresh_rows.into_iter().map(|mut row| {
                        row.pending = true;
                        row
                    }));
                }
                match failed {
                    Some(e) => {
                        if untaken {
                            lane.untaken.insert(ask.request);
                        } else if !held {
                            lane.untaken.remove(&ask.request);
                        }
                        trouble.get_or_insert(e.context(format!("{}#{}", ask.repo, ask.pr)));
                    }
                    None => {
                        if !held {
                            lane.untaken.remove(&ask.request);
                        }
                        any_sent = true;
                    }
                }
            }
            if !dispatched.is_empty() {
                let save = self.record_dispatched_gates(lane, r, s, &dispatched);
                if let Err(e) = save.await {
                    lane.pending_gates.push(dispatched);
                    return Err(e);
                }
                wide_begun += started_count;
            }
            if uncertain {
                break;
            }
        }
        match trouble {
            Some(e) if !any_sent => Err(e),
            _ => Ok(any_sent || dropped),
        }
    }

    /// Persist `AskedOn` rows for fresh asks once a builder has accepted, recorded, or
    /// timed out on at least one request. Always promotes any matching `pending` rows on the
    /// same `main` to live in place so a request confirmed after a timeout keeps its original
    /// dispatch order.
    pub(super) async fn record_dispatched_gates(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        gates: &[AskedOn],
    ) -> Result<()> {
        let mut slot = r.slot.lock().await;
        self.journal(&mut slot, &lane.repo, &s.figures).await?;
        let journal = slot.journal.as_mut().context("no lease")?;
        let open: BTreeSet<String> = journal
            .queue()
            .asks()
            .iter()
            .map(|ask| ask.request.clone())
            .collect();
        let gates: Vec<_> = gates
            .iter()
            .filter(|row| open.contains(&row.request))
            .cloned()
            .collect();
        if gates.is_empty() {
            return Ok(());
        }
        if let Err(e) = journal.promote_gates(gates).await {
            self.let_go(&lane.repo, &mut slot).await;
            return Err(e);
        }
        lane.gates = journal.gates().to_vec();
        Ok(())
    }

    /// Save the main of each of these gates, as a restart has to ask by the same one.
    /// Entries that left meanwhile are dropped from `open`. So are requests on a staged base
    /// under a lease that has not moved the fence: an earlier holder could still delete it.
    /// Fresh gates subject to live admission are recorded after they are dispatched.
    /// `false`: none is left.
    pub(super) async fn save_gates(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        open: &mut Vec<Asking>,
        unkept: &mut Option<anyhow::Error>,
    ) -> Result<bool> {
        let mut slot = r.slot.lock().await;
        self.journal(&mut slot, &lane.repo, &s.figures).await?;
        let fenced = slot.held_fence().is_some();
        let journal = slot.journal.as_mut().context("no lease")?;
        if !fenced {
            for asking in open.iter_mut() {
                let all = std::mem::take(&mut asking.requests);
                let on_main = |m: &Draft| asking.staged(m, &lane.gates).is_none();
                let (left, held): (Vec<_>, Vec<_>) = all.into_iter().partition(on_main);
                asking.requests = left;
                if !held.is_empty() {
                    let e = anyhow::anyhow!("the fence of the staged bases has not moved");
                    unkept.get_or_insert(e.context(asking.unkept()));
                }
            }
            open.retain(|asking| !asking.requests.is_empty());
        }
        let saved = async {
            journal.refresh().await?;
            open.retain(|asking| journal.queue().asks().contains(&asking.ask));
            let mut gates = Vec::new();
            for asking in open.iter().filter(|asking| !asking.fresh()) {
                for request in &asking.requests {
                    let saved = journal.gates();
                    gates.push(plan::asked_on(
                        &asking.ask,
                        request,
                        saved,
                        asking.base.as_ref(),
                    )?);
                }
            }
            let hub = self.hub.as_ref();
            let mut sent = Vec::new();
            for asking in open.iter() {
                for request in &asking.requests {
                    let row = SentGate::of(&asking.ask, request)?;
                    // One more row does no harm, so what cannot be read counts as not there.
                    if !plan::recorded(hub, &row.build).await.unwrap_or(false) {
                        sent.push(row);
                    }
                }
            }
            let mut over = BTreeSet::new();
            for row in journal.sent().iter().filter(|row| !sent.contains(row)) {
                if self.is_over(lane, row).await {
                    over.insert(row.build.clone());
                }
            }
            journal.send_gates(gates, sent, &over).await
        };
        if let Err(e) = saved.await {
            self.let_go(&lane.repo, &mut slot).await;
            return Err(e);
        }
        lane.gates = journal.gates().to_vec();
        lane.sent = journal.sent().to_vec();
        Ok(!open.is_empty())
    }

    /// Whether nothing is left to stop by this row alone: the builder recorded the build or did
    /// not take it, it is stopped, or its pull request is over.
    pub(super) async fn is_over(&self, lane: &Lane, row: &SentGate) -> bool {
        let told = lane.asked.get(&row.request).map(|(_, told)| told);
        let pulls = lane.visits.as_ref().map(Visits::pulls);
        if matches!(told, Some(Told::Late { .. } | Told::Refused { .. }))
            || pulls.is_some_and(|pulls| !pulls.contains(&row.pr))
        {
            return true;
        }
        let hub = self.hub.as_ref();
        plan::recorded(hub, &row.build).await.unwrap_or(false)
            || cancel::is_stopped(hub, &row.build).await.unwrap_or(false)
    }

    pub(super) async fn send(
        &self,
        s: &Settings,
        request: Draft,
        until: Time,
    ) -> Result<(String, Told)> {
        let id = request.id.clone().context("missing gate id")?;
        let answer = request_gate(self.hub.as_ref(), &self.gate_delays, request, until).await?;
        let Answer::Reply(m) = answer else {
            anyhow::bail!("no builder answered gate request {id}");
        };
        let (_, reply) = Reply::of(&m.body)
            .filter(|(of, _)| *of == id && is_service(&m.env.sender, "builder"))
            .context("invalid reply to a gate request")?;
        let again = self.now() + seconds(s.figures.retry_seconds);
        let told = match (reply.state, reply.reason) {
            (Said::Refused, Some(why)) if why == plan::LATE => Told::Late { again },
            (Said::Refused, why) => Told::Refused {
                why: why.unwrap_or_else(|| "refused".into()),
                again,
            },
            _ => Told::Accepted,
        };
        Ok((id, told))
    }
}

/// Candidate `(unit, platform)` pairs from the landing settings for a gate with live admission.
pub(super) fn admission_targets(
    primary: &str,
    rows: &Value,
    units: &BTreeSet<String>,
    libs: &BTreeSet<String>,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Some(map) = rows.as_object() else {
        return out;
    };
    let mut push_row = |unit: &str| {
        if let Some(verdicts) = map.get(unit).and_then(|r| r["verdicts"].as_array()) {
            for platform in verdicts.iter().filter_map(Value::as_str) {
                out.push((unit.to_owned(), platform.to_owned()));
            }
        }
    };
    push_row(primary);
    if primary == plan::KIT {
        for unit in map.keys() {
            if plan::is_unit(unit) && units.contains(unit) && !libs.contains(unit) {
                push_row(unit);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kit_admission_targets_use_only_units_in_the_tree() {
        let row = json!({"verdicts": ["linux-x86_64"]});
        let rows = json!({
            "kit": {"verdicts": ["linux-x86_64", "macos-arm64"]},
            "contracts": row,
            "repository": row,
            "builder": row,
            "recipe": row,
            "tree": row,
        });
        let units = BTreeSet::from(["builder".to_owned(), "tree".to_owned()]);
        let libs = BTreeSet::from(["recipe".to_owned()]);
        let without_spare = admission_targets(plan::KIT, &rows, &units, &libs);
        let mut with_spare = rows.clone();
        with_spare["future"] = row;
        assert_eq!(
            admission_targets(plan::KIT, &with_spare, &units, &libs),
            without_spare
        );
        assert_eq!(
            without_spare,
            vec![
                ("kit".into(), "linux-x86_64".into()),
                ("kit".into(), "macos-arm64".into()),
                ("builder".into(), "linux-x86_64".into()),
                ("tree".into(), "linux-x86_64".into()),
            ]
        );
    }
}
