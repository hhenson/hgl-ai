use super::*;

pub(super) struct Candidate<'a> {
    pub(super) alone: bool,
    pub(super) flow: Option<crate::flow::Flow>,
    pub(super) ask: &'a LandAsk,
    pub(super) answered: Asked,
    pub(super) view: View,
    /// What it changes, which chose its gate.
    pub(super) unit: String,
    pub(super) scope: Vec<String>,
    pub(super) rows: Value,
}

pub(super) fn gate_free(candidates: &[Candidate<'_>]) -> bool {
    !candidates.is_empty()
        && candidates.iter().all(|c| c.flow.is_some())
        && !crate::flow::Flow::gate(candidates.iter().filter_map(|c| c.flow.as_ref()))
}

pub(super) fn concerns(candidates: &[Candidate<'_>], m: &Message) -> bool {
    candidates
        .iter()
        .any(|c| m.place.seq > c.view.through && c.view.concerns(m))
}

impl Lander {
    pub(super) async fn train_tail(
        &self,
        candidates: &[Candidate<'_>],
        through: u64,
    ) -> Result<(u64, bool)> {
        let place = self.newest().await?;
        ensure!(place >= through, "train event history moved back");
        let mut turns = false;
        for seq in through + 1..=place {
            let event = self.attempt_event(seq).await?;
            ensure!(!concerns(candidates, &event), "news during train decision");
            turns |= event.env.kind == "evt.bridge.turn";
        }
        Ok((place, turns))
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn land_train<'f, 'a: 'f>(
        &'f self,
        s: &'f Settings,
        r: &'f Repo,
        remote: &'f Remotes,
        mark: String,
        work: TrainWork,
        candidates: &'f [Candidate<'a>],
        live: Option<Batch>,
    ) -> futures::future::BoxFuture<'f, Result<()>> {
        Box::pin(self.land_train_inner(s, r, remote, mark, work, candidates, live))
    }

    #[allow(clippy::too_many_arguments)]
    async fn land_train_inner(
        &self,
        s: &Settings,
        r: &Repo,
        remote: &Remotes,
        mark: String,
        work: TrainWork,
        candidates: &[Candidate<'_>],
        live: Option<Batch>,
    ) -> Result<()> {
        let repo = &candidates.first().context("empty train")?.ask.repo;
        let full = s.full(repo);
        let empty = Works::new();
        let holds = || self.settings.for_repo(repo).hold_labels;
        let news = || {
            r.heard
                .lock()
                .expect("heard")
                .iter()
                .flatten()
                .any(|m| concerns(candidates, m))
        };
        let last = candidates
            .iter()
            .map(|c| c.view.through)
            .min()
            .context("no train history")?;
        let scopes: Vec<Vec<_>> = candidates
            .iter()
            .map(|c| c.scope.iter().map(String::as_str).collect())
            .collect();
        let mut checks = Vec::new();
        for ((c, scope), member) in candidates.iter().zip(&scopes).zip(&work.gate.members) {
            let gate = Self::decision_gate(
                s,
                Ok(&c.answered),
                &c.view,
                scope,
                &full,
                &c.unit,
                &c.rows,
                &empty,
                &holds,
                &news,
                &|| Box::pin(async { Ok(()) }),
            );
            // Do not block a withdrawal while the forge refreshes risk.
            let proving = {
                let mut slot = r.slot.lock().await;
                ensure!(slot.fenced, "lost train fence");
                let journal = self.journal(&mut slot, repo, &s.figures).await?;
                journal.proving(remote, &gate, &member.staged).await?
            };
            let proof = if work.stack.is_some() {
                proving.wait(&gate).await?
            } else {
                match proving.train(&gate).await {
                    Ok(proof) => proof,
                    Err(e) => {
                        let hold = e.downcast::<risk::Persistent>()?;
                        let mut slot = r.slot.lock().await;
                        ensure!(slot.fenced, "lost train fence");
                        let journal = self.journal(&mut slot, repo, &s.figures).await?;
                        let active = journal.train_gate().cloned();
                        ensure!(
                            active.as_ref() == (!work.passes.is_empty()).then_some(&work.gate)
                                && journal.queue().asks().contains(c.ask),
                            "train changed during risk refresh"
                        );
                        let mut wait = journal.review_wait().clone();
                        wait.hold_risk(&c.ask.request, hold);
                        journal
                            .save_train(journal.train().to_vec(), active, wait)
                            .await?;
                        // The caller schedules another formation after a passed gate.
                        return Ok(());
                    }
                }
            };
            checks.push(MemberCheck {
                planned: c.flow.as_ref(),
                ask: c.ask,
                gate,
                proof,
                through: c.view.through,
            });
        }
        let mut slot = r.slot.lock().await;
        ensure!(slot.fenced, "lost train fence");
        let journal = self.journal(&mut slot, repo, &s.figures).await?;
        let through = AtomicU64::new(last);
        let tail = || async {
            let _ = self.settings.refresh_rules(self.hub.as_ref()).await;
            let (place, turns) = self
                .train_tail(candidates, through.load(Ordering::Relaxed))
                .await?;
            through.store(place, Ordering::Relaxed);
            Ok((place, turns))
        };
        *r.heard.lock().expect("heard") = Some(Vec::new());
        let stack = work.stack.is_some();
        let allowed = || {
            ensure!(
                s.write_v5 == self.settings.for_repo(repo).write_v5,
                "v5 writer setting changed"
            );
            let now = self.settings.for_repo(repo);
            ensure!(
                s.write_scoped == now.write_scoped
                    && s.write_v9_repositories.contains(repo)
                        == now.write_v9_repositories.contains(repo),
                "scoped writer setting changed"
            );
            if stack {
                let now = self.settings.for_repo(repo);
                ensure!(
                    now.figures.stack_ahead > 0 && !now.train_repositories.contains(repo),
                    "stack landing disabled"
                );
            }
            if let Some(batch) = live {
                self.check_train_enabled(repo, batch)
            } else {
                Ok(())
            }
        };
        let result = journal
            .dispatch_train(remote, mark, work, &checks, tail, allowed)
            .await;
        *r.heard.lock().expect("heard") = None;
        self.settle(journal, remote, |j| self.show_count(repo, j))
            .await?;
        self.show_count(repo, journal);
        if candidates.iter().any(|c| {
            journal
                .queue()
                .asks()
                .iter()
                .any(|a| a.request == c.ask.request)
        }) {
            if let Err(e) = result {
                if e.is::<crate::journal::PushRefused>()
                    && let Some(action) = journal.flow_retry().await
                {
                    return Err(e.context(action));
                }
                return Err(e);
            }
            anyhow::bail!("train did not land");
        }
        Ok(())
    }
}
