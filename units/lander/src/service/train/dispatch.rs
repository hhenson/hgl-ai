use super::*;

impl Lander {
    #[inline(never)]
    pub(super) fn dispatch_passed<'f, 'a: 'f>(
        &'f self,
        lane: &'f mut Lane,
        r: &'f Repo,
        s: &'f Settings,
        work: TrainWork,
        candidates: &'f [Candidate<'a>],
        statuses: &'f mut [(&'a LandAsk, (usize, usize), Judged)],
    ) -> futures::future::BoxFuture<'f, Result<()>> {
        Box::pin(self.dispatch_passed_inner(lane, r, s, work, candidates, statuses))
    }

    async fn dispatch_passed_inner(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        work: TrainWork,
        candidates: &[Candidate<'_>],
        statuses: &mut [(&LandAsk, (usize, usize), Judged)],
    ) -> Result<()> {
        let live = lane.train.as_ref().expect("preview").live;
        if let Some(batch) = live {
            self.check_train_enabled(&lane.repo, batch)?;
        }
        for (ask, place, judged) in statuses {
            if candidates
                .iter()
                .any(|c| c.ask.request == ask.request && c.flow.is_some())
            {
                if !work.passes.is_empty() {
                    judged.standing.train_passed();
                }
                let body = self.status_now(ask, judged, *place).await?;
                if lane.told.get(&ask.request) != Some(&body) {
                    self.tell(ask, &body).await?;
                    lane.told.insert(ask.request.clone(), body);
                }
            }
        }
        let remote = lane.remotes.as_ref().context("no Git remotes")?;
        let mark = lane.mark.take().context("no train mark")?;
        self.land_train(s, r, remote, mark, work, candidates, live)
            .await
    }

    pub(super) fn check_train_enabled(&self, repo: &str, batch: Batch) -> Result<()> {
        let current = self.settings.for_repo(repo);
        ensure!(
            (current.train_repositories.contains(repo) || (batch.single() && current.write_v5))
                && batch.host_allows(current.figures.batch),
            "train dispatch paused"
        );
        let file = landing_file(&current)?;
        ensure!(!follow::is_followed(&file, repo), follow::REFUSED);
        Ok(())
    }

    /// The same, and that a red train may still cost what these settings say. Asked right
    /// before a refusal or a send, as a look can take long.
    pub(super) fn check_train_figures(&self, s: &Settings, repo: &str, batch: Batch) -> Result<()> {
        self.check_train_enabled(repo, batch)?;
        ensure!(
            self.settings.current().figures.red_builds == s.figures.red_builds,
            "figures.red_builds changed"
        );
        Ok(())
    }

    /// Say once in the log what holds the train back, and keep it for `land status`.
    pub(in super::super) async fn save_held(
        &self,
        repo: &str,
        r: &Repo,
        s: &Settings,
        held: Option<Held>,
    ) -> Result<()> {
        let mut slot = r.slot.lock().await;
        let journal = self.journal(&mut slot, repo, &s.figures).await?;
        if journal.train_held() == held.as_ref() {
            return Ok(());
        }
        journal.refresh().await?;
        if let Some(held) = &held {
            tracing::warn!(
                repo,
                spent = held.spent,
                next = held.next,
                figure = held.figure,
                command = %held.command,
                "figures.red_builds holds the train back: it waits for a person"
            );
        }
        journal.save_train_held(held).await
    }

    /// The gate of a train, or a probe of one. `figures.red_builds` bounds what a red one
    /// costs beyond its first gate. Past it the train waits for a person.
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn train_gate<'f>(
        &'f self,
        s: &'f Settings,
        r: &'f Repo,
        remote: &'f Remotes,
        active: &'f TrainGate,
        tip: Tip,
        view: &'f View,
        saved: (&'f TrainJobs, &'f plan::Asked, (usize, bool)),
        train: &'f mut Train,
    ) -> futures::future::BoxFuture<'f, Result<Progress>> {
        Box::pin(self.train_gate_inner(s, r, remote, active, tip, view, saved, train))
    }

    #[allow(clippy::too_many_arguments)]
    async fn train_gate_inner(
        &self,
        s: &Settings,
        r: &Repo,
        remote: &Remotes,
        active: &TrainGate,
        tip: Tip,
        view: &View,
        (jobs, answers, (before, charged)): (&TrainJobs, &plan::Asked, (usize, bool)),
        train: &mut Train,
    ) -> Result<Progress> {
        let originals =
            complete_originals(&view.events, &view.passed).map_err(anyhow::Error::msg)?;
        let repo = tip.ask.repo.clone();
        let mended;
        let answers = match train.plan_only {
            true => answers,
            false => {
                mended = self.mended(s, r, &repo, active).await?;
                &mended
            }
        };
        let most = s.figures.red_builds;
        let spent = Cost::of(jobs, answers, charged);
        let cost = before + spent.extra();
        let proof = tip
            .prove(
                (self.hub.as_ref(), &self.cancellations),
                active,
                &train.planned,
                (jobs, answers),
                &originals,
                seconds(s.figures.retry_seconds),
            )
            .await?;
        let waits = match proof {
            Proof::Passed(_) if active.search.is_some() && most == 0 => {
                train.hold(active, (cost, 0), most);
                return Ok(Progress::Waiting);
            }
            Proof::Passed(passes) if active.search.is_some() => {
                return Ok(Progress::Narrow(Probe {
                    passes,
                    ..Probe::default()
                }));
            }
            Proof::Passed(passes) => {
                return Ok(Progress::Passed(Box::new(TrainWork {
                    gate: active.clone(),
                    stack: None,
                    passes,
                })));
            }
            Proof::Waiting(waits) => waits,
        };
        train.refused = waits.why;
        if train.plan_only {
            return Ok(Progress::Waiting);
        }
        if waits.stuck {
            let why = train.refused.take().unwrap_or_default();
            let then = "Nothing is asked for until that is mended. A drop of a member gives the \
                        rest a new gate";
            train.stop(&why, then);
            return Ok(Progress::Waiting);
        }
        if !waits.failures.is_empty() {
            // Then a person decides, also in a search that began before.
            let more = active.unprobed(charged);
            if most == 0 || (more > 0 && cost + more > most as usize) {
                // The gate has failed whoever decides, so the rest of it is of no use.
                if s.gate.stop_on_failure {
                    let why = format!("ended: the gate failed on {}", waits.failures[0].platform);
                    let stop = Some((&*why, seconds(s.figures.ask_seconds)));
                    let ended = self
                        .cancellations
                        .train_ended(&self.hub, &repo, active, jobs, answers, stop);
                    if let Err(e) = ended.await {
                        let why = crate::redact::redact(&format!("{e:#}"));
                        tracing::warn!(repo, %why, "could not stop the rest of a failed gate");
                    }
                }
                train.hold(active, (cost, more), most);
                return Ok(Progress::Waiting);
            }
            return Ok(Progress::Narrow(Probe {
                failures: waits.failures,
                ..Probe::default()
            }));
        }
        let requests =
            train.affordable(active, &spent, (cost, most), waits.requests, waits.running);
        if !requests.is_empty() {
            self.send_train(s, r, remote, &repo, active, requests, train.live)
                .await?;
        }
        Ok(Progress::Waiting)
    }

    /// A saved answer can deny a build that the builder records as this gate's own, where the
    /// reply was lost or damaged. The record counts, and the answer is corrected.
    pub(super) async fn mended(
        &self,
        s: &Settings,
        r: &Repo,
        repo: &str,
        active: &TrainGate,
    ) -> Result<plan::Asked> {
        let mut slot = r.slot.lock().await;
        let journal = self.journal(&mut slot, repo, &s.figures).await?;
        self.mend_answers(journal, repo, active).await?;
        Ok(journal.train_answers().clone())
    }

    pub(super) async fn mend_answers(
        &self,
        journal: &mut Journal,
        repo: &str,
        active: &TrainGate,
    ) -> Result<()> {
        let (head, base) = (&active.tip().merge, &active.members[0].staged.main);
        let mut own = plan::Asked::new();
        for (id, job) in journal.train_jobs() {
            let Some((owner, plan::Told::Late { .. } | plan::Told::Refused { .. })) =
                journal.train_answers().get(id)
            else {
                continue;
            };
            let key = format!("doc.builder.build.{}", job.build);
            let doc = self.hub.doc_get(&key).await?;
            if doc.is_some_and(|doc| {
                plan::owns_gate(&doc.value, repo, head, base, job.target(), &job.build, id)
            }) {
                own.insert(id.clone(), (owner.clone(), plan::Told::Accepted));
            }
        }
        if own.is_empty() {
            return Ok(());
        }
        journal.refresh().await?;
        journal.save_train_answers(active, own).await
    }

    /// Keep the tip on the forge, save each job, then send them together.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn send_train(
        &self,
        s: &Settings,
        r: &Repo,
        remote: &Remotes,
        repo: &str,
        active: &TrainGate,
        requests: Vec<Draft>,
        live: Option<Batch>,
    ) -> Result<()> {
        let head = &active.tip().merge;
        let owner = active.request()?;
        let name = crate::landing::ahead_ref(head);
        match remote.ws.remote_ref(&remote.forge, &name).await? {
            Some(at) => ensure!(at == *head, "unexpected train ref"),
            None => {
                if let Some(batch) = live {
                    self.check_train_enabled(repo, batch)?;
                }
                remote.keep_ahead(head).await?
            }
        }
        ensure!(
            remote.ws.remote_ref(&remote.forge, MAIN).await?.as_ref()
                == Some(&active.members[0].staged.main),
            "main moved before train gate"
        );
        let mut slot = r.slot.lock().await;
        ensure!(slot.held_fence().is_some(), "train ref is not fenced");
        let journal = self.journal(&mut slot, repo, &s.figures).await?;
        journal.refresh().await?;
        if let Some(batch) = live {
            self.check_train_figures(s, repo, batch)?;
        }
        let until = hgl_ai_kit::clock::whole_second_up(self.now() + seconds(s.figures.ask_seconds));
        let previous = journal.train_jobs().clone();
        journal.sending_train(active, &requests, until).await?;
        if let Some(batch) = live
            && let Err(paused) = self.check_train_figures(s, repo, batch)
        {
            journal.unsent_train(active, previous).await?;
            return Err(paused);
        }
        drop(slot);
        let mut replies = plan::Asked::new();
        let mut error = None;
        for answer in join_all(
            requests
                .into_iter()
                .map(|request| self.send(s, request, until)),
        )
        .await
        {
            match answer {
                Ok((id, told)) => {
                    replies.insert(id, (owner.clone(), told));
                }
                Err(e) => error = Some(e),
            }
        }
        if !replies.is_empty() {
            let mut slot = r.slot.lock().await;
            let journal = self.journal(&mut slot, repo, &s.figures).await?;
            journal.refresh().await?;
            journal.save_train_answers(active, replies).await?;
        }
        error.map_or(Ok(()), Err)
    }
}
