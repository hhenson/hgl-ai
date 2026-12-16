use super::*;

impl<J: Journal> Deployer<'_, J> {
    async fn enter(&mut self, state: State) -> Result<()> {
        let now = self.hub.now();
        if let Some(stage) = self.record.state.stage() {
            let elapsed = now.saturating_sub(self.record.since_us).max(0) as u64;
            self.record
                .seconds
                .insert(stage.into(), elapsed / 1_000_000);
        }
        self.record.since_us = now;
        self.record.state = state;
        self.hub.save(&self.record).await
    }

    async fn notify(&mut self, fresh: bool) -> Result<()> {
        if let Some(sha) = self.record.pending.take() {
            let why = self
                .record
                .failed
                .get(&sha)
                .ok_or_else(|| other("missing deploy failure"))?;
            // Only the writer of the intent may publish. On restart an
            // unavailable receipt must neither replay nor stall an Idle hub.
            let confirmed = if fresh {
                self.hub.alert(&sha, why).await.is_ok()
            } else {
                self.hub.delivered(&sha).await.unwrap_or(false)
            };
            if !confirmed {
                self.record.unconfirmed.insert(sha);
            }
            self.hub.save(&self.record).await?;
        }
        Ok(())
    }

    async fn finish(&mut self, why: Option<&str>, broken: bool) -> Result<()> {
        self.record.reason = why.map(String::from);
        if let (Some(why), Some(sha)) = (why, &self.record.work)
            && !self.record.failed.contains_key(sha)
        {
            self.record.failed.insert(sha.clone(), why.into());
            self.record.pending = Some(sha.clone());
        }
        if !broken {
            self.record.work = None;
            self.record.prior = None;
        }
        self.enter(if broken { State::Broken } else { State::Idle })
            .await?;
        self.notify(true).await
    }

    fn change(&self) -> Result<(String, String)> {
        match (&self.record.work, &self.record.prior) {
            (Some(main), Some(base))
                if main != base
                    && hgl_ai_proto::check_head(main).is_ok()
                    && hgl_ai_proto::check_head(base).is_ok() =>
            {
                Ok((main.clone(), base.clone()))
            }
            _ => Err(other("invalid deploy transaction")),
        }
    }

    // Compare both slots before rollback. A failed install before the D2
    // journal switch must never undo the preceding successful deployment.
    fn pair(&self, status: &Status, installed: &str, previous: &str) -> bool {
        self.local
            .resolve(&status.installed)
            .is_ok_and(|s| s == installed)
            && status
                .previous
                .as_deref()
                .is_some_and(|stamp| self.local.resolve(stamp).is_ok_and(|s| s == previous))
    }

    async fn healthy(&self, sha: &str) -> bool {
        let Ok(switched) = self.local.switched_at() else {
            return false;
        };
        let since = self.record.since_us;
        let elapsed = self.hub.now().saturating_sub(since).max(0) as u64;
        let budget = Duration::from_secs(300).saturating_sub(Duration::from_micros(elapsed));
        wait_for_evidence(budget, Duration::from_secs(10), || async {
            (self
                .hub
                .daemons(sha, since.max(switched))
                .await
                .unwrap_or(false)
                && self.local.started(Service::Coord, switched)
                && self.local.started(Service::Console, switched)
                && self.local.started(Service::Scheduler, switched)
                && (!self.services.slack || self.local.started(Service::Slack, switched)))
            .then_some(())
        })
        .await
        .is_some()
    }

    // A dying probe can retain D2's lock for its full 120-second timeout.
    // Retry observations only. Never repeat install or rollback on a read error.
    async fn inspect(&self) -> Option<Inspection> {
        let budget = Duration::from_secs(150);
        let deadline = tokio::time::Instant::now() + budget;
        wait_for_evidence(budget, Duration::from_secs(5), || async {
            self.local
                .inspect(|| deadline.saturating_duration_since(tokio::time::Instant::now()))
                .ok()
        })
        .await
    }

    async fn restore(&mut self, already_restored: bool) -> Result<()> {
        let (main, base) = self.change()?;
        if !already_restored {
            if self.record.state != State::RollingBack {
                self.enter(State::RollingBack).await?;
            }
            self.local.apply(Verb::Rollback);
        }
        let Some(Inspection::Complete(s)) = self.inspect().await else {
            self.record.installed = None;
            return self.finish(Some("rollback status failed"), true).await;
        };
        self.record.installed = self.local.resolve(&s.installed).ok();
        if s.owed || !self.pair(&s, &base, &main) {
            return self.finish(Some("rollback failed"), true).await;
        }
        if self.record.state != State::Restoring {
            self.enter(State::Restoring).await?;
        }
        if !self.healthy(&base).await {
            return self
                .finish(Some("previous daemons not healthy after rollback"), true)
                .await;
        }
        let why = self
            .record
            .reason
            .clone()
            .unwrap_or_else(|| "interrupted deploy".into());
        self.finish(Some(&format!("{why}, rolled back")), false)
            .await
    }

    async fn reconcile(&mut self, just_invoked: bool) -> Result<()> {
        let (main, base) = self.change()?;
        let reverting = matches!(self.record.state, State::RollingBack | State::Restoring);
        match self.inspect().await {
            Some(Inspection::Incomplete { candidate, prior })
                if self.local.resolve(&candidate).is_ok_and(|sha| sha == main)
                    && self.local.resolve(&prior).is_ok_and(|sha| sha == base) =>
            {
                self.record.installed = None;
                self.record.reason = Some("incomplete transaction".into());
            }
            Some(Inspection::Complete(s)) if self.pair(&s, &main, &base) => {
                self.record.installed = Some(main.clone());
                if !reverting && !s.owed {
                    if self.record.state != State::Verifying {
                        self.enter(State::Verifying).await?;
                    }
                    if self.healthy(&main).await {
                        return self.finish(None, false).await;
                    }
                    self.record.reason = Some("daemon verification failed".into());
                } else if s.owed {
                    self.record.reason = Some("installed checks failed".into());
                }
            }
            Some(Inspection::Complete(s)) if reverting && self.pair(&s, &base, &main) => {
                return self.restore(true).await;
            }
            Some(Inspection::Complete(s))
                if matches!(
                    self.record.state,
                    State::Building | State::Checking | State::Installing
                ) && !s.owed
                    && self
                        .local
                        .resolve(&s.installed)
                        .is_ok_and(|sha| sha == base) =>
            {
                // An observed failed invocation is conclusive. A persisted
                // intent alone is not. Discard its ticket and rebuild next tick.
                self.record.installed = Some(base);
                return self
                    .finish(just_invoked.then_some("install did not commit"), false)
                    .await;
            }
            _ => {
                self.record.installed = None;
                return self
                    .finish(Some("cannot identify installed transaction"), true)
                    .await;
            }
        }
        self.restore(false).await
    }

    pub(super) async fn recover(&mut self) -> Result<()> {
        self.notify(false).await?;
        match self.record.state {
            State::Idle | State::Broken => Ok(()),
            _ => self.reconcile(false).await,
        }
    }

    pub(super) async fn round(&mut self) -> Result<()> {
        let start = self.hub.now();
        self.record.last_round = hgl_ai_proto::utc_stamp(
            chrono::DateTime::from_timestamp_micros(start)
                .ok_or_else(|| other("invalid deploy clock"))?,
        );
        self.notify(false).await?;
        if self.record.state == State::Broken {
            return self.hub.save(&self.record).await;
        }
        if self.record.state != State::Idle {
            return self.reconcile(false).await;
        }
        let main = self.local.fetch()?;
        let s = match self
            .inspect()
            .await
            .ok_or_else(|| other("deploy status unavailable"))?
        {
            Inspection::Complete(s) => s,
            Inspection::Incomplete { candidate, prior } => {
                self.record.work = Some(self.local.resolve(&candidate)?);
                self.record.prior = Some(self.local.resolve(&prior)?);
                self.record.reason = Some("interrupted helper".into());
                self.record.installed = None;
                return self.restore(false).await;
            }
        };
        let Ok(base) = self.local.resolve(&s.installed) else {
            self.record.work = Some(main);
            self.record.installed = None;
            return self
                .finish(Some("unknown or ambiguous installed commit"), true)
                .await;
        };
        self.record.installed = Some(base.clone());
        if s.owed {
            self.record.work = Some(base);
            return self
                .finish(Some("persistent installed check failure"), true)
                .await;
        }
        if main == base || self.record.failed.contains_key(&main) {
            return self.hub.save(&self.record).await;
        }
        // A rollback to an unsigned baseline could never prove restoration.
        if !self.hub.daemons(&base, self.local.switched_at()?).await? {
            self.record.reason = Some("waiting for signed baseline readiness".into());
            return self.hub.save(&self.record).await;
        }
        self.record.seconds.clear();
        self.record.seconds.insert(
            "fetch".into(),
            self.hub.now().saturating_sub(start).max(0) as u64 / 1_000_000,
        );
        self.record.work = Some(main.clone());
        self.record.prior = Some(base.clone());
        self.record.reason = None;
        if !self.local.descends(&base, &main)? {
            return self
                .finish(
                    Some("Forge main does not descend from installed commit"),
                    false,
                )
                .await;
        }
        self.enter(State::Building).await?;
        if self.local.build(&main, &s.artifacts).is_err() {
            return self.finish(Some("build or staging failed"), false).await;
        }
        self.enter(State::Checking).await?;
        if self.local.check(&main, &base).is_err() {
            return self.finish(Some("check refused"), false).await;
        }
        // Never reuse a check across a landing, fetch error or ambiguous stamp.
        let latest = self.local.fetch();
        if latest.as_ref().ok() != Some(&main) {
            self.finish(None, false).await?;
            return latest.map(drop);
        }
        if self.local.resolve(&main[..12]).as_ref().ok() != Some(&main)
            || self.local.resolve(&s.installed).as_ref().ok() != Some(&base)
        {
            return self.finish(Some("stamp changed after check"), false).await;
        }
        // The build may have outlived several heartbeat leases.
        if !self.hub.daemons(&base, self.local.switched_at()?).await? {
            return self.finish(None, false).await;
        }
        self.enter(State::Installing).await?;
        // The final advertisement orders this handoff against landings.
        // No journal write or other await separates it from invoking D2.
        match self.local.still_main(&main) {
            Ok(true) => {}
            latest => {
                self.finish(None, false).await?;
                return latest.map(drop);
            }
        }
        // The helper may have switched slots even on a nonzero exit. Its
        // journal and installed verification, never the exit alone, decide.
        self.local.apply(Verb::Install);
        self.reconcile(true).await
    }
}

async fn wait_for_evidence<T, F: Future<Output = Option<T>>>(
    budget: Duration,
    every: Duration,
    mut observe: impl FnMut() -> F,
) -> Option<T> {
    let mut retry = tokio::time::interval(every);
    retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tokio::time::timeout(budget, async {
        loop {
            retry.tick().await;
            if let Some(result) = observe().await {
                return result;
            }
        }
    })
    .await
    .ok()
}
