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

    async fn notify(&mut self) -> Result<()> {
        if let Some(sha) = &self.record.pending {
            let why = self
                .record
                .failed
                .get(sha)
                .ok_or_else(|| other("missing deploy failure"))?;
            self.hub.alert(sha, why).await?;
            self.record.pending = None;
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
        self.notify().await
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
        let mut heartbeat = tokio::time::interval(Duration::from_secs(10));
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tokio::time::timeout(budget, async {
            loop {
                heartbeat.tick().await;
                if self.hub.daemons(sha, since).await.unwrap_or(false)
                    && self.local.started(Service::Coord, switched)
                    && self.local.started(Service::Console, switched)
                    && self.local.started(Service::Scheduler, switched)
                    && (!self.services.slack || self.local.started(Service::Slack, switched))
                {
                    return;
                }
            }
        })
        .await
        .is_ok()
    }

    async fn restore(&mut self, already_restored: bool) -> Result<()> {
        let (main, base) = self.change()?;
        if !already_restored {
            if self.record.state != State::RollingBack {
                self.enter(State::RollingBack).await?;
            }
            self.local.apply(Verb::Rollback);
        }
        let Ok(Inspection::Complete(s)) = self.local.inspect() else {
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

    async fn reconcile(&mut self) -> Result<()> {
        let (main, base) = self.change()?;
        let reverting = matches!(self.record.state, State::RollingBack | State::Restoring);
        match self.local.inspect() {
            Ok(Inspection::Incomplete { candidate, prior })
                if main.starts_with(&candidate) && base.starts_with(&prior) =>
            {
                self.record.installed = None;
                self.record.reason = Some("incomplete transaction".into());
            }
            Ok(Inspection::Complete(s)) if self.pair(&s, &main, &base) => {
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
            Ok(Inspection::Complete(s)) if reverting && self.pair(&s, &base, &main) => {
                return self.restore(true).await;
            }
            Ok(Inspection::Complete(s))
                if self.record.state == State::Installing
                    && !s.owed
                    && self.local.resolve(&s.installed)? == base =>
            {
                return self.finish(Some("install did not commit"), false).await;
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
        self.notify().await?;
        match self.record.state {
            State::Idle | State::Broken => Ok(()),
            // No ticket survives the process that requested it.
            State::Building | State::Checking => {
                self.finish(Some("build or check interrupted"), false).await
            }
            _ => self.reconcile().await,
        }
    }

    pub(super) async fn round(&mut self) -> Result<()> {
        let start = self.hub.now();
        self.record.last_round = hgl_ai_proto::utc_stamp(
            chrono::DateTime::from_timestamp_micros(start)
                .ok_or_else(|| other("invalid deploy clock"))?,
        );
        if self.record.state == State::Broken && self.record.pending.is_none() {
            return self.hub.save(&self.record).await;
        }
        if self.record.state != State::Idle || self.record.pending.is_some() {
            return self.recover().await;
        }
        let main = self.local.fetch()?;
        let s = match self.local.inspect()? {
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
        self.enter(State::Installing).await?;
        // The helper may have switched slots even on a nonzero exit. Its
        // journal and installed verification, never the exit alone, decide.
        self.local.apply(Verb::Install);
        self.reconcile().await
    }
}
