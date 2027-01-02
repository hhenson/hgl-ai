use super::*;

impl Lander {
    /// Check published main independently of the proposed prefix, before even
    /// the visit sweep asks the receiver. Remove only entries we settled here.
    #[inline(never)]
    pub(in super::super) fn check_main<'f>(
        &'f self,
        lane: &'f mut Lane,
        r: &'f Repo,
        s: &'f Settings,
        asks: &'f mut Vec<(LandAsk, (usize, usize))>,
        conflicts: &'f mut BTreeSet<u64>,
        scope: impl Fn(u64) -> bool + Send + Sync + 'f,
    ) -> futures::future::BoxFuture<'f, Result<()>> {
        Box::pin(self.check_main_inner(lane, r, s, asks, conflicts, scope))
    }

    async fn check_main_inner(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        asks: &mut Vec<(LandAsk, (usize, usize))>,
        conflicts: &mut BTreeSet<u64>,
        scope: impl Fn(u64) -> bool,
    ) -> Result<()> {
        let mut removed = BTreeSet::new();
        if !asks.iter().any(|(a, _)| scope(a.pr)) {
            return Ok(());
        }
        let remote = lane.remotes.as_ref().context("no Git remotes")?;
        let main = &remote
            .ws
            .remote_ref(&remote.forge, MAIN)
            .await?
            .context("main is absent")?;
        // A landing changes the base for everyone, but the workspace usually
        // has the new main and the waiting heads already. Fetch only missing
        // histories. The live refs are checked before refusal or admission.
        if !crate::git::preview(remote.ws.commit_exists(main)).await? {
            let fetched = remote
                .ws
                .fetch_ref_history(&remote.forge, MAIN, "refs/hgl/main")
                .await?;
            ensure!(
                fetched.as_ref() == Some(main),
                "main moved during train formation"
            );
        }
        let pending: Vec<_> = asks
            .iter()
            .filter(|(ask, _)| {
                scope(ask.pr)
                    && main != &ask.head
                    && !lane
                        .merges
                        .get(&ask.request)
                        .is_some_and(|m| m.matches(main, ask))
            })
            .collect();
        for group in pending.chunks(s.figures.train_reads as usize) {
            self.keep_lease(&lane.repo, r, s).await?;
            let results = {
                let remote = lane.remotes.as_ref().context("no Git remotes")?;
                let ws = &remote.ws;
                let fetch = Mutex::new(());
                let probe = async |ask: &LandAsk| {
                    if !ws.commit_exists(&ask.head).await? {
                        // Only fetch writes the shared scratch ref and FETCH_HEAD.
                        let _fetch = fetch.lock().await;
                        self.keep_lease(&lane.repo, r, s).await?;
                        let fetched = ws
                            .fetch_ref_history(&remote.forge, &pull_ref(ask.pr), "refs/hgl/head")
                            .await?;
                        ensure!(
                            fetched.as_ref() == Some(&ask.head),
                            "head moved during train formation"
                        );
                    }
                    ws.batch_tree(main, &ask.head).await
                };
                crate::git::preview(join_all(group.iter().map(|(ask, _)| probe(ask)))).await
            };
            // Apply results in queue order. Refusal still checks the live refs.
            for (&(ask, place), probe) in group.iter().zip(results) {
                if let Ok(Some(tree)) = probe {
                    lane.merges.insert(
                        ask.request.clone(),
                        Merges {
                            main: main.clone(),
                            head: ask.head.clone(),
                            tree,
                            staged: None,
                            paths: None,
                        },
                    );
                    continue;
                }

                let remote = lane.remotes.as_ref().context("no Git remotes")?;
                let pull = pull_ref(ask.pr);
                if remote.ws.remote_ref(&remote.forge, &pull).await?.as_ref() != Some(&ask.head) {
                    // Even a locally present object can be unrelated to this pull.
                    // Let the usual judgement give a moved head its own reason.
                    continue;
                }
                probe?;
                self.same_evt().await?;
                let (issues, _) =
                    risk::issues(self.hub.as_ref(), &ask.repo, &s.full(&ask.repo), ask.pr).await?;
                // Merge conflict reporting does not judge visit-bound evidence.
                let (mut view, task) = self.read_change(lane, ask, issues, false, None).await?;
                ensure!(!lane.unread, "incomplete train history");
                let mut judged = Judged {
                    batch: Some(lane.batch),
                    through: view.newest(),
                    main: Some(main.clone()),
                    fetched: true,
                    ..Default::default()
                };
                if let Some(reason) = over(ask, &view, task) {
                    judged.standing.take::<()>(1, Err(reason));
                } else {
                    judged
                        .standing
                        .take::<()>(6, Err(gone("CONFLICT", "the head conflicts with main")));
                }
                let (end, why) = judged.standing.end().context("missing conflict decision")?;
                let mut wait = self.unsure(lane, ask, &judged).await?;
                if wait.is_none() {
                    self.tell(lane, r, s, ask, judged.status(ask, *place)?)
                        .await?;
                    ensure!(
                        !view.extend(self.hub.as_ref(), self.newest().await?).await?,
                        "news during conflict decision"
                    );
                    wait = self.unsure(lane, ask, &judged).await?;
                }
                if let Some(reason) = wait {
                    ensure!(!lane.unread, "incomplete train history");
                    lane.main_wait
                        .insert(ask.request.clone(), (main.clone(), view.newest(), reason));
                    conflicts.insert(ask.pr);
                    continue;
                }
                let remote = lane.remotes.as_ref().context("no Git remotes")?;
                ensure!(
                    remote.ws.remote_ref(&remote.forge, MAIN).await?.as_ref() == Some(main)
                        && remote.ws.remote_ref(&remote.forge, &pull).await?.as_ref()
                            == Some(&ask.head),
                    "head or main moved"
                );
                if lane.train.as_ref().is_none_or(|train| train.live.is_some()) {
                    self.check_train_enabled(&lane.repo, lane.batch)?;
                }
                ensure!(
                    self.terminal(r, s, ask, &judged, end, &why).await?,
                    "train queue changed"
                );
                conflicts.insert(ask.pr);
                removed.insert(ask.request.clone());
            }
        }
        compact(asks, &removed);
        Ok(())
    }

    pub(in super::super) async fn hold_train(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        asks: &[(LandAsk, (usize, usize))],
        why: &str,
    ) -> Result<()> {
        for (ask, place) in asks {
            let mut judged = Judged {
                batch: Some(lane.batch),
                ..Judged::default()
            };
            judged.standing.word = lane.words.get(&ask.request).cloned();
            judged.standing.gone = true;
            judged.standing.replace(5, on(5, why));
            judged.standing.replace(9, on(9, "waiting to form a train"));
            let body = judged.status(ask, *place)?;
            self.tell(lane, r, s, ask, body).await?;
        }
        Ok(())
    }

    /// Settle saved pushes before this point. Do not start a retry, a probe
    /// or another push while the operator takes the repository out of service.
    pub(in super::super) async fn drain_train(&self, j: &mut Journal, repo: &str) -> Result<bool> {
        self.clean_ahead(j, &self.settings.current().figures, true)
            .await?;
        let Some(gate) = j.train_gate().cloned() else {
            capacity::release(self.hub.as_ref(), j, repo).await?;
            return Ok(false);
        };
        ensure!(!j.outstanding(), "a train push still needs settlement");
        if self
            .cancellations
            .train_ended(
                &self.hub,
                repo,
                &gate,
                j.train_jobs(),
                j.train_answers(),
                None,
            )
            .await?
            .is_none()
        {
            return Ok(false);
        }
        self.mend_answers(j, repo, &gate).await?;
        j.save_train(Vec::new(), None, Default::default()).await?;
        capacity::release(self.hub.as_ref(), j, repo).await?;
        Ok(true)
    }

    /// [Self::drain_train] of a repository that is not served any more.
    pub(in super::super) async fn drain_followed(
        &self,
        slot: &mut Slot,
        repo: &str,
        figures: &Figures,
    ) -> Result<bool> {
        if !Journal::needs_drain(self.hub.as_ref(), repo).await? {
            return Ok(false);
        }
        if slot.journal.is_none() {
            let ttl = seconds(figures.lease_seconds);
            Journal::mend_train(self.hub.clone(), repo, &self.holder, ttl, &self.mended).await?;
        }
        let j = self.journal(slot, repo, figures).await?;
        self.drain_train(j, repo).await
    }
}

/// Keep the original queue snapshot, minus only our own refusals.
pub(super) fn compact(asks: &mut Vec<(LandAsk, (usize, usize))>, removed: &BTreeSet<String>) {
    if removed.is_empty() {
        return;
    }
    asks.retain(|(a, _)| !removed.contains(&a.request));
    let total = asks.len();
    for (index, (_, place)) in asks.iter_mut().enumerate() {
        *place = (index + 1, total);
    }
}
