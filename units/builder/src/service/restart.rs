use super::*;

/// What a start submits only after it has looked at every record: until then a release
/// could pack a producer that this start replaces.
#[derive(Default)]
pub(super) struct Later {
    /// Each replacement, after the ID of the record that saved it.
    pub(super) replacements: Vec<(String, Value)>,
    /// The builds whose `fresh` is to be settled, once the replacements have their last IDs.
    pub(super) fresh: Vec<String>,
    /// The queued builds of the unit `release`.
    pub(super) releases: Vec<String>,
}

impl Worker {
    pub async fn drained(&self) {
        let mut finished = self.finished.subscribe();
        while !self.active.lock().unwrap().is_empty() {
            finished.changed().await.expect("the sender lives in self");
        }
    }

    /// After the last build: a successor runs already, and has only the shared file to
    /// learn these peaks from. A next start finds them in the hub's records too.
    pub async fn share_peaks(&self, h: &dyn Hub) {
        let share = async || {
            let lane = self.lane.clone();
            let share = move || lane.pool().is_none_or(|p| p.share_peaks());
            tokio::task::spawn_blocking(share).await.unwrap_or(true)
        };
        if !share().await {
            self.kept_pause(h).await;
            share().await;
        }
    }

    /// What [`Worker::start`] does with the former builds, for a test without its task.
    pub async fn reconcile_runs(&self, h: Bus) -> Result<()> {
        self.settle_runs(h.clone()).await?;
        self.free_kept(h.as_ref(), None).await;
        self.look_at_landings(h.as_ref()).await;
        Ok(())
    }

    pub(super) async fn reclaim_stages(&self, only: Option<&str>) -> Result<()> {
        let worker = self.clone();
        let only = only.map(str::to_owned);
        let scan = move || {
            crate::pack::reclaim_stages(&worker.lane, |id| {
                only.as_deref().is_none_or(|build| build == id)
                    && !worker.handed_over()
                    && !worker.held_beside(id)
            })
        };
        if let Err(error) = tokio::task::spawn_blocking(scan).await? {
            tracing::warn!(%error, "cannot recover pack staging directories");
        }
        Ok(())
    }

    /// Settle the builds that a former start left. This asks tree nothing.
    pub(super) async fn settle_runs(&self, h: Bus) -> Result<()> {
        self.reclaim_stages(None).await?;
        let history = self.history(h.as_ref()).await?;
        // Before any build starts, so that its steps reserve what former ones used.
        if let Some(pool) = self.lane.pool().cloned() {
            let host = self.lane.cfg.host.clone();
            let builds: Vec<Value> = history
                .values()
                .filter(|doc| doc.value["host"] == host && doc.value["reused"].is_null())
                .map(|doc| doc.value.clone())
                .collect();
            if !builds.is_empty() {
                let _ = tokio::task::spawn_blocking(move || pool.learn(&builds, &host)).await;
            }
        }
        if h.host().is_some() {
            self.share_placements(h.as_ref(), None).await?;
        }
        let mut later = Later::default();
        for (name, d) in history.iter() {
            let id = name.strip_prefix(PREFIX).unwrap_or(name);
            if d.value["host"] != self.lane.cfg.host || self.held_beside(id) {
                continue;
            }
            if let Err(error) = self.reconcile_run(&h, d.as_ref().clone(), &mut later).await {
                self.pass_over(h.as_ref(), id, error).await?;
            }
        }
        drop(history);
        self.forget_ends(h.as_ref()).await?;
        self.submit_later(&h, later).await?;
        if h.host().is_some() {
            self.resume_artifacts(h.clone(), true).await?;
            // Recovery may have finished a build without waking its peers.
            owner::replace(h.as_ref(), landing::WAKE, json!({})).await?;
        }
        Ok(())
    }

    pub(super) async fn submit_later(&self, h: &Bus, mut later: Later) -> Result<()> {
        // A release packs the others' new work.
        later
            .replacements
            .sort_by_key(|(_, r)| r["unit"] == "release");
        for (old, r) in later.replacements {
            if let Err(error) = self.submit_replacement(h, &old, r).await {
                self.pass_over(h.as_ref(), &old, error).await?;
            }
        }
        for id in later.fresh {
            let _marking = self.marking.lock().await;
            if let Err(error) = settle_fresh(h.as_ref(), &id).await {
                self.pass_over(h.as_ref(), &id, error).await?;
            }
        }
        for id in later.releases {
            self.dispatch(h.clone(), id);
        }
        Ok(())
    }

    /// One record that cannot be settled must not keep the others waiting.
    pub(super) async fn pass_over(
        &self,
        h: &dyn Hub,
        id: &str,
        error: anyhow::Error,
    ) -> Result<()> {
        if is_away(&error) {
            return Err(error);
        }
        ensure!(self.leads(h).await?, "successor took over");
        tracing::error!(%id, %error,
            "cannot settle a build of a former start; if it is pending, \
             `hgl-ai build override end {id} --reason TEXT` ends it");
        Ok(())
    }

    /// Settle the build `d` of this host, which a former start left.
    pub(super) async fn reconcile_run(&self, h: &Bus, d: Doc, later: &mut Later) -> Result<()> {
        let id = field(&d.value, "id")?;
        if accepted::is_unplaced(&d.value) {
            // The watch places it.
            return Ok(());
        }
        if h.host().is_some()
            && d.value["status"] == "pass"
            && d.value["purpose"] == "artifact"
            && d.value["package_present"] != self.has_package(work(&d.value))
        {
            self.refresh_presence(h.as_ref(), id).await?;
        }
        let id = id.to_owned();
        if fresh_of(&d.value).is_some() {
            later.fresh.push(id.clone());
        }
        let r = &d.value["replacement"];
        let replaced = &d.value["replaced"];
        let next = replaced["by"].as_str().filter(|_| r.is_object());
        if let Some(next) = next {
            let saved = h.doc_get(&key(next)).await?;
            // Another build can have taken the ID since.
            if saved.is_none_or(|s| !same_build(&s.value, r, &self.lane.cfg.host)) {
                later.replacements.push((id.clone(), r.clone()));
            }
        }
        let d = self.claim_record(h.as_ref(), d).await?;
        if d.value["status"] == "queued" {
            if d.value["unit"] == "release" {
                later.releases.push(id);
            } else {
                self.dispatch(h.clone(), id);
            }
        } else {
            // Before its result can be published, as deploy acts on that.
            let needs_stamp = unstamped(&d.value)?;
            if needs_stamp {
                let replacement = self.replace_unstamped(h.as_ref(), &id).await?;
                if let Some(r) = replacement {
                    later.replacements.push((id.clone(), r));
                }
            }
            if needs_stamp || pending(&d.value) || d.value["published"] != true {
                self.recover(h.as_ref(), &id, None).await?;
            } else {
                self.keep(h.as_ref(), &d.value).await;
            }
        }
        Ok(())
    }

    /// A builder from before the commit stamp left this pass, whose program deploy could
    /// never verify (hgl-ai#3507). Replace it as `fresh` does, so that deploy refuses it
    /// from now on. The one write also saves the new build, which a restart then submits.
    pub(super) async fn replace_unstamped(&self, h: &dyn Hub, id: &str) -> Result<Option<Value>> {
        loop {
            let mut d = get(h, id).await?;
            let old = &d.value;
            if !unstamped(old)? {
                return Ok(None);
            }
            let by = free_id(h, id).await?;
            let mut r = self.initial(h, &by, old["asked"].clone());
            rank::ask_at(&mut r, h.clock().now());
            retry_of(&mut r, old);
            if !old["without"].is_null() {
                r["without"] = old["without"].clone();
            }
            d.value["replaced"] = json!({"by":by});
            d.value["replacement"] = r.clone();
            match h.doc_update(&d.name, d.value, d.revision).await {
                Ok(_) => {
                    tracing::info!(%id, %by, "replaced an artifact without a commit stamp");
                    return Ok(Some(r));
                }
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Submit the replacement `r` that the record of `old` has saved. Its ID is not
    /// reserved: where another build has it, the record gets another one first.
    pub(super) async fn submit_replacement(
        &self,
        h: &Bus,
        old: &str,
        expected: Value,
    ) -> Result<Reply> {
        self.finish_submission(h.as_ref(), old, || async {
            loop {
                // A lost reply or a concurrent recovery on the next owner
                // can advance the link. Always follow the winning revision.
                let mut source = get(h.as_ref(), old).await?;
                let mut r = source.value["replacement"].clone();
                ensure!(
                    r["id"] == source.value["replaced"]["by"]
                        && same_build(&r, &expected, &self.lane.cfg.host),
                    "replacement changed"
                );
                let mut created = Creation::New;
                match self.submit_once(h, &mut r, &mut created).await {
                    // Another submitter withdrew the provisional row and may
                    // already have written a different ID on the source.
                    Err(error) if error.is::<Withdrawn>() => continue,
                    Err(error) if error.is::<IdTaken>() => {}
                    result => return result,
                }
                let by = free_id(h.as_ref(), old).await?;
                source.value["replaced"]["by"] = by.clone().into();
                source.value["replacement"]["id"] = by.clone().into();
                match h
                    .doc_update(&source.name, source.value, source.revision)
                    .await
                {
                    Ok(_) => tracing::info!(%old, %by, "another build has the ID of a replacement"),
                    Err(HubError::Conflict { .. }) => continue,
                    Err(e) => return Err(e.into()),
                }
            }
        })
        .await
    }

    pub(super) async fn recover(
        &self,
        h: &dyn Hub,
        id: &str,
        error: Option<&anyhow::Error>,
    ) -> Result<()> {
        let mut d = get(h, id).await?;
        ensure!(d.value["host"] == self.lane.cfg.host, "different builder");
        if pending(&d.value) {
            self.check_owner(&d.value)?;
            // Without an error it is a former start's build. Its checkout is kept, and the
            // caller frees it after.
            if error.is_some() && !d.value["taking_tree"].is_null() {
                match self.free_owned(h, id).await {
                    Ok(true) => {
                        d.value.as_object_mut().unwrap().remove("taking_tree");
                    }
                    Ok(false) => {}
                    // The build ends all the same, and the checkout is kept: it is tried
                    // again (`waits.kept_retry`).
                    Err(error) => tracing::warn!(%id, %error, "cannot free a checkout yet"),
                }
            }
            // The hub may not have taken the last progress of the build.
            if let Some(crate::lane::Unsupervised(last)) = error.and_then(|e| e.downcast_ref()) {
                progress::save_final_progress(&mut d.value, self.lane.platform(), last)?;
                if !last.steps.is_empty() {
                    d.value["steps"] = json!(
                        crate::summary::portable_with(last, self.lane.artifacts_listed.get()).steps
                    );
                }
            }
            cut_short(&mut d.value);
            // Checkout can be the first time we see the requested steps.
            if let Some(error) = error {
                if let Some(conflict) = error.downcast_ref::<crate::lane::ready::Conflict>() {
                    d.value["conflict"] = conflict.0.clone();
                }
                if error.is::<crate::lane::InvalidSteps>() || error.is::<crate::lane::WrongTarget>()
                {
                    d.value["not_run_cause"] = "invalid-request".into();
                }
                let reason = error.to_string();
                self.finish(h, d, Some(&reason)).await
            } else {
                self.finish(h, d, Some("builder restarted")).await
            }
        } else {
            self.keep(h, &d.value).await;
            publish(h, &d.value, &self.lane).await
        }
    }
}
