use super::*;

impl Worker {
    /// Start a build whose queued record is on the hub, or wake the successor for it.
    /// A successor that came after this look at the owner finds the record in the queue.
    /// One that came before may have missed it, so without the wake the caller must not
    /// accept the build: the same request again gets here again.
    pub(super) async fn start_queued(&self, h: Bus, id: &str) -> Result<()> {
        if self.leads(h.as_ref()).await? {
            self.dispatch(h, id.into());
        } else {
            self.wake_successor(h.as_ref()).await?;
        }
        Ok(())
    }

    /// Run the queued build `id` on the worker's own connection. `h` is the caller's, and
    /// serves only a worker that was never started.
    pub(super) fn dispatch(&self, h: Bus, id: String) {
        // Looked at again once that process has let it go.
        if self.held_beside(&id) {
            return;
        }
        let h = self.own.lock().unwrap().clone().unwrap_or(h);
        let cancel = Cancel::default();
        let mut active = self.active.lock().unwrap();
        // Looked at with `active` held: see `Worker::claimed`. The build stays queued for the
        // next start.
        if self.shutdown.is_cancelled() || active.contains_key(&id) {
            return;
        }
        active.insert(id.clone(), cancel.clone());
        // Before the job runs: the hub can hold it up behind one that was asked later.
        let asked = self.slots.number();
        let worker = self.clone();
        tokio::spawn(async move {
            let _active = deadline::Active(&worker, &id);
            let result = worker.supervise(h.clone(), &id, &cancel, asked).await;
            let mut lost = worker.lost(h.as_ref(), &id).await;
            if !lost {
                if let Err(error) = result {
                    if let Some(why) = error.downcast_ref::<deadline::Interrupted>() {
                        tracing::error!(%id, %why, "builder job interrupted");
                        let ended = worker
                            .insist(h.as_ref(), &id, || worker.interrupted(h.as_ref(), &id, why));
                        if let Err(e) = ended.await {
                            tracing::error!(%id,%e,"publication needs recovery");
                        }
                        worker.release_after_stop(h.clone(), id.clone());
                    } else {
                        tracing::error!(%id,%error,"publication needs recovery");
                    }
                }
                let ended =
                    worker.insist(h.as_ref(), &id, || worker.artifact_ended(h.as_ref(), &id));
                if let Err(e) = ended.await {
                    tracing::error!(%id,%e,"landing needs recovery");
                }
                // A successor can have taken the build since, and ended it.
                lost = worker.lost(h.as_ref(), &id).await;
            }
            if lost {
                tracing::warn!(%id, "build left to the successor");
                worker.leave(h.as_ref(), &id).await;
                worker.forget_moved(h.as_ref(), &id).await;
            } else if worker.handed_over() {
                // Before the build's file is let go.
                worker.end_obeyed(h.as_ref(), &id).await;
            }
        });
    }

    /// Give back a tree that a fenced build still has. Its record is the successor's, and
    /// may say nothing of the tree. A successor with the same tree finds it there, by the
    /// build that tree names as the user. One on another machine does not, so this worker
    /// goes on trying.
    pub(super) async fn leave(&self, h: &dyn Hub, id: &str) {
        if !self.lane.holds(id) && !self.reserved.lock().unwrap().contains_key(id) {
            return;
        }
        let mut told = false;
        // An attempt reached its limit, and its writer still has the tree. Another one
        // would only wait for that writer.
        let mut expired = false;
        loop {
            expired &= self.slots.writing(id);
            let unproven = expired
                || match self.release_owned(h, id).await {
                    Ok(Outcome::Freed | Outcome::Lent) => return,
                    Ok(Outcome::Kept) => {
                        tracing::warn!(%id, "a command may still write in the tree of a lost build");
                        true
                    }
                    Err(e) => {
                        tracing::error!(%id,%e,"cannot give back the tree of a lost build");
                        expired = e.is::<deadline::Expired>() && self.slots.writing(id);
                        expired
                    }
                };
            if !told {
                match self.wake_successor(h).await {
                    Ok(()) => told = true,
                    Err(e) => tracing::error!(%id,%e,"cannot tell the successor of the tree"),
                }
            }
            // The new owner of a remote root has the same tree, and lets this worker do
            // nothing there any more. The checkout is its to free. That does not end a writer
            // that has expired here, and the exit must not wait for it either.
            if told && self.lane.exec.superseded() {
                if expired {
                    self.slots.leave_writer(id);
                }
                return;
            }
            // Such a command or writer may never end. A stop does not wait for it: the next
            // start here finds the tree. The writer keeps its hold and the build's file.
            let may_stop = unproven && told;
            tokio::select! {
                () = cancelled(&self.shutdown), if may_stop => {
                    self.slots.leave_writer(id);
                    return;
                }
                () = self.slots.writer_done(id), if expired => expired = false,
                () = self.kept_pause(h) => {}
            }
        }
    }

    // Only reuse successful stronger checks across purposes. A failed
    // change check must never stand in for an artifact build on main.
    pub(super) async fn successful_work(
        &self,
        h: &dyn Hub,
        proof: &Value,
        compared: Option<&str>,
    ) -> Result<Option<Summary>> {
        let leader = get(h, work(proof)).await?.value;
        // Neither a restatement nor its producer may defer work across purposes.
        for record in [proof, &leader] {
            for key in ["steps", "test_plan"] {
                if record[key]
                    .as_array()
                    .is_some_and(|rows| rows.iter().any(|row| row.get("left_for").is_some()))
                {
                    return Ok(None);
                }
            }
        }
        // A Ready pass saved before #6137 can point to an iterate build.
        if leader["status"] != "pass"
            || leader["purpose"] == "iterate"
            || leader["host"] != self.lane.cfg.host
            || !leader["replaced"].is_null()
            || leader["removed"] == true
            || !leader["without"].is_null()
            || compared.is_some_and(|base| {
                proof["compared"] != base
                    || leader["compared"] != base
                    || (leader["purpose"] != "ready" && leader["base_sha"] != base)
            })
            || !self
                .lane
                .cfg
                .root
                .join("artifacts")
                .join(work(proof))
                .is_dir()
        {
            return Ok(None);
        }
        Ok(Some(serde_json::from_value(leader)?))
    }

    #[cfg(test)]
    pub(super) async fn ready_gate(
        &self,
        h: &dyn Hub,
        r: &Value,
    ) -> Result<Option<(Summary, Value)>> {
        let history = self.history(h).await?;
        self.ready_gate_with_history(h, r, &history).await
    }

    async fn ready_gate_with_history(
        &self,
        h: &dyn Hub,
        r: &Value,
        history: &hgl_ai_kit::HeldDocs,
    ) -> Result<Option<(Summary, Value)>> {
        let b = asked_body(&r["asked"]);
        // A request without a key needs no program: reading the installed one can fail.
        if self
            .lane
            .ready_input(b, field(r, "base")?, &Value::Null)
            .is_none()
        {
            return Ok(None);
        }
        let rows = history.values().map(|doc| &doc.value);
        let landed = self.landed_checks(rows.clone());
        let (lane, repo) = (self.lane.clone(), field(r, "repo")?.to_owned());
        // The program's health is a process: the build's end has to stop it too.
        let checks = self.blocking(self.writing(r)?, move || {
            let installed = match lane.installed_checks(&repo) {
                Ok(installed) => installed,
                Err(error)
                    if !crate::exec::build_stop().stop.is_cancelled() && !landed.is_empty() =>
                {
                    tracing::warn!(%repo, %error, "bypassing ready reuse: installed checks unavailable");
                    return anyhow::Ok(None);
                }
                Err(error) => return Err(error),
            };
            anyhow::Ok(Some(lane.checks_choice(installed.as_ref(), &landed)))
        });
        let Some(checks) = checks.await?? else {
            return Ok(None);
        };
        let base = field(r, "base")?;
        let Some(k) = self.lane.ready_key(b, base, &checks) else {
            return Ok(None);
        };
        let compared = (b["unit"] == crate::unit::REPOSITORY).then_some(base);
        for proof in rows.rev() {
            if proof["purpose"] == "ready"
                && proof["ready_key"] == k
                && proof["status"] == "pass"
                && (b["recipe_rev"].is_null() || b["recipe_rev"] == proof["recipe_rev"])
                && let Some(leader) = self.successful_work(h, proof, compared).await?
            {
                let own: Summary = serde_json::from_value(r.clone())?;
                let mut answer = admit::answer(own, &leader, ReuseKind::Pass, h.clock().now());
                answer.base_sha = Some(base.into());
                return Ok(Some((answer, proof.clone())));
            }
        }
        Ok(None)
    }

    pub(super) async fn landed_work(&self, h: &dyn Hub, r: &Value) -> Result<Option<Summary>> {
        let b = asked_body(&r["asked"]);
        if r["purpose"] != "artifact"
            || r["unit"] == "release"
            || b["cold"] == true
            || b["measurement"] == true
            || !r["without"].is_null()
            || !r["replaces"].is_null()
        {
            return Ok(None);
        }
        let history = self.history(h).await?;
        for doc in history.values().rev() {
            let gate = &doc.value;
            if gate["purpose"] == "gate"
                && gate["status"] == "pass"
                && gate["work_key"] == r["work_key"]
                && let Some(leader) = self.successful_work(h, gate, None).await?
            {
                return Ok(Some(leader));
            }
        }
        Ok(None)
    }

    pub(super) async fn run_job(
        &self,
        h: Bus,
        id: &str,
        cancel: &Cancel,
        asked: u64,
    ) -> Result<()> {
        loop {
            match self.run_queued(h.clone(), id, cancel, asked).await {
                Err(error) if error.is::<QueuedAgain>() => deadline::queued(),
                Err(error) if error.is::<listed::Left>() => return Ok(()),
                result => return result,
            }
        }
    }

    /// The build `d` could not be prepared, for `error`. If `fresh` took the input of a
    /// release after its last look in the queue, the release is queued again. Gives the
    /// error that ends this attempt. `claim`: as for [`Self::queue_again`].
    pub(super) async fn not_prepared(
        &self,
        h: &dyn Hub,
        d: &mut Doc,
        waiting: Value,
        claim: Option<&str>,
        error: anyhow::Error,
        cancel: &Cancel,
    ) -> Result<anyhow::Error> {
        if error.is::<crate::lane::gates::Returned>() {
            self.returned(field(&d.value, "id")?, Outcome::Freed);
            return self.put_back(h, d, waiting, claim).await;
        }
        let Some(missing) = error.downcast_ref::<MissingInput>() else {
            self.save_openings(h, d).await;
            return Ok(error);
        };
        #[cfg(all(test, feature = "integration"))]
        if let Some(barrier) = &self.missing_input {
            barrier.wait().await;
            barrier.wait().await;
        }
        // The new build can end at any time. One list of the records shows it either as
        // still to come or as a package.
        let history = listed!(self, h, d, cancel, self.history(h));
        let rows = values(&history);
        let here = self.package(&rows, &d.value, &missing.unit, &missing.version);
        if here.is_none()
            && self
                .replaced_among(h, &d.value, rows.iter().copied())
                .await?
                .is_none()
        {
            self.save_openings(h, d).await;
            return Ok(error);
        }
        self.queue_again(h, d, waiting, claim).await
    }

    /// Whether `fresh` replaced a package that the release `r` has chosen, and it can choose
    /// another one, now or once a new build ends.
    pub(super) async fn repacks(&self, h: &dyn Hub, r: &Value) -> Result<bool> {
        let Some(packed) = r["packed"].as_array().filter(|_| r["unit"] == "release") else {
            return Ok(false);
        };
        let (os, arch) = (self.lane.exec.platform(), self.lane.arch.as_str());
        let host = &self.lane.cfg.host;
        let history = self.history(h).await?;
        let rows = values(&history);
        let mut replaced = false;
        for p in packed {
            let (unit, version) = (field(p, "unit")?, field(p, "version")?);
            let stands = rows.iter().any(|v| {
                v["unit"] == unit
                    && p["build"] == work(v)
                    && package_available(rows.iter().copied(), v, r, host, os.as_str(), arch)
            });
            if stands {
                continue;
            }
            if self.package(&rows, r, unit, version).is_some() {
                return Ok(true);
            }
            replaced = true;
        }
        Ok(replaced
            && self
                .replaced_among(h, r, rows.iter().copied())
                .await?
                .is_some())
    }

    /// Free the checkout of the build `d` and queue it again as `waiting`, its record from
    /// the claim of its place: the packages of a release are then chosen anew. `claim` is the document of
    /// the inputs that it leads, which are no longer its own. Gives the error that ends this
    /// attempt.
    pub(super) async fn queue_again(
        &self,
        h: &dyn Hub,
        d: &mut Doc,
        waiting: Value,
        claim: Option<&str>,
    ) -> Result<anyhow::Error> {
        self.phase(h, d, "cleanup").await?;
        ensure!(
            self.free_owned(h, field(&d.value, "id")?).await?,
            "an earlier command may still run in the checkout"
        );
        self.put_back(h, d, waiting, claim).await
    }

    /// [`Self::queue_again`] for a build that has no checkout any more. It asks tree nothing.
    pub(super) async fn put_back(
        &self,
        h: &dyn Hub,
        d: &mut Doc,
        mut waiting: Value,
        claim: Option<&str>,
    ) -> Result<anyhow::Error> {
        let id = field(&d.value, "id")?;
        // Before the record: a follower reads the claim again once the record changes.
        if let Some(name) = claim {
            while let Some(led) = h.doc_get(name).await?
                && led.value["id"] == id
            {
                match h.doc_delete(name, led.revision).await {
                    Ok(()) => break,
                    Err(HubError::Conflict { .. }) => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        deadline::clear(&mut waiting);
        waiting["status"] = "queued".into();
        if !d.value["gate_place"].is_null() {
            waiting["gate_place"] = d.value["gate_place"].clone();
        }
        if !d.value["openings"].is_null() {
            waiting["openings"] = d.value["openings"].clone();
        }
        if let Some(end) = d.value.get("reservation_ended") {
            waiting["reservation_ended"] = end.clone();
        }
        d.value = waiting;
        self.save(h, d).await?;
        Ok(QueuedAgain.into())
    }

    /// Put `d` back in the queue for the next builder, however long the hub does not take it.
    /// The build has no checkout any more.
    async fn leave_queued(
        &self,
        h: &dyn Hub,
        d: &Doc,
        waiting: Value,
        claim: Option<&str>,
    ) -> Result<()> {
        // Its limit must not end a build that is the next builder's.
        deadline::queued();
        let id = field(&d.value, "id")?;
        self.insist(h, id, || async {
            if get(h, id).await?.value["status"] == "queued" {
                // An earlier try took effect, and its answer was lost.
                return anyhow::Ok(());
            }
            let mut d = d.clone();
            self.put_back(h, &mut d, waiting.clone(), claim)
                .await
                .map(drop)
        })
        .await
    }

    /// Whether the task of `r` is over, for a build that moved here. The cleanup of the task
    /// can have looked for its builds here just before that. A later cleanup finds it.
    pub(super) async fn moved_task_over(&self, h: &dyn Hub, r: &Value) -> Result<bool> {
        Ok((!r["moved"].is_null() || accepted::is_placed(r)) && self.task_over(h, r).await?)
    }

    /// Why the build `r` must not begin, if it was stopped or its task is over.
    pub(super) async fn stopped(&self, h: &dyn Hub, r: &mut Value) -> Result<Option<String>> {
        if let Some(reason) = cancel::reason(h, r).await? {
            return Ok(Some(reason));
        }
        if let Some(by) = self.superseded(h, r).await? {
            let reason = superseded::reason(&by);
            r["superseded_by"] = by.into();
            return Ok(Some(reason));
        }
        if r["status"] == "queued"
            && let Some(by) = self.replaced_landing(h, r).await?
        {
            let reason = landing::replaced_reason(&by);
            r["superseded_by"] = by.into();
            return Ok(Some(reason));
        }
        if self.moved_task_over(h, r).await? {
            r["not_run_cause"] = "ended".into();
            return Ok(Some(absent::TASK_OVER.into()));
        }
        // However it came into the queue.
        if !self.may_replace(h, r).await? {
            return Ok(Some(rebuild::UNPROVEN.into()));
        }
        Ok(None)
    }

    pub(super) async fn run_queued(
        &self,
        h: Bus,
        id: &str,
        cancel: &Cancel,
        asked: u64,
    ) -> Result<()> {
        let Some((mut d, end_asked)) = self.take_queued(h.as_ref(), id, cancel).await? else {
            return Ok(());
        };
        fixed::check_record(&d.value)?;
        // Its submission stopped before it could look.
        if !ids::keeps(h.as_ref(), &d.value).await? {
            return ids::withdraw(h.as_ref(), &d.value).await;
        }
        if end_asked {
            // Its end was asked for while another builder had it, which gave it back. The
            // record first: whoever finds the wish ends the build.
            self.conclude(h.as_ref(), d, Some("ended")).await?;
            return self
                .insist(h.as_ref(), id, || self.forget_end(h.as_ref(), id))
                .await;
        }
        let hub = h.as_ref();
        if let Some(reason) = listed!(self, hub, &mut d, cancel, self.stopped(hub, &mut d.value)) {
            return self.conclude(hub, d, Some(&reason)).await;
        }
        let claimed = self.claim_as(h.as_ref(), &mut d, cancel, asked).await?;
        let Some((main_guard, slot)) = claimed else {
            return Ok(());
        };
        // Only a build that has begun: a queued one stays for the next builder.
        let stop = cancel.clone();
        let _ending = self.ending.hook(move || stop.cancel());
        // The wait for its turn can have been long, and not every stop reaches this build:
        // one can name only the build that it replaces.
        if let Some(reason) = listed!(self, hub, &mut d, cancel, self.stopped(hub, &mut d.value)) {
            return self.conclude(hub, d, Some(&reason)).await;
        }
        let r = &mut d.value;
        let b = asked_body(&r["asked"]);
        if !ready::allows(
            b,
            self.lane.exec.platform().as_str(),
            &self.lane.arch,
            r["ready_placement"].is_string(),
        ) || b["host"].as_str().is_some_and(|a| a != self.lane.cfg.host)
        {
            unsupported(h.as_ref(), r);
            return self.conclude(h.as_ref(), d, None).await;
        }
        ensure!(!cancel.is_cancelled(), "ended");
        if let Some(id) = r["for"].as_str() {
            let named = get(h.as_ref(), id).await?;
            let source = get(h.as_ref(), work(&named.value)).await?;
            ensure!(
                named.value["unit"] == r["unit"]
                    && named.value["repo"] == r["repo"]
                    && named.value["status"] == "pass"
                    && source.value["removed"] != true
                    && source.value["host"] == self.lane.cfg.host,
                "no matching artifact"
            );
            r["artifact_source"] = source.value["id"].clone();
        }
        // One list for the reuse, the usual times, the place and the checks of this start.
        let history = listed!(self, hub, &mut d, cancel, self.history(hub));
        let r = &mut d.value;
        if r["purpose"] == "gate"
            && r["replaces"].is_null()
            && r["compile_only"].is_null()
            && let Some((summary, proof)) = self
                .ready_gate_with_history(h.as_ref(), r, &history)
                .await?
        {
            r["fingerprint"] = proof["fingerprint"].clone();
            r["work_key"] = proof["work_key"].clone();
            for k in PLAN {
                if !proof[k].is_null() {
                    r[k] = proof[k].clone();
                }
            }
            return self.complete(h.as_ref(), d, summary, cancel).await;
        }
        // Until preparation identifies the recipe, use the history across recipes.
        let rows = || history.values().map(|doc| &doc.value);
        deadline::usual(progress::median(rows(), r, false));
        // The recipe is known later. Then these tell its usual time without another list.
        let passes = progress::passes(&history, r);
        let choose_main = r["purpose"] == "ready"
            && r["ready_main"].is_null()
            && r["resolved"]["main"].is_null()
            && self.lane.cfg.waits.get().ready_mode.get(field(r, "repo")?)
                == Some(&crate::waits::ReadyMode::Merged);
        // Both kinds of merge can establish a detached primary checkout
        // on a host where no author works on this task.
        if r["purpose"] == "gate" || choose_main || r["ready_main"].is_string() {
            r["gate_place"] = rows()
                .any(|old| {
                    old["host"] == r["host"]
                        && old["repo"] == r["repo"]
                        && task_issue(old) == task_issue(r)
                        && old["gate_place"] == true
                        && old["gone"] != true
                })
                .into();
        }
        if !choose_main && r["purpose"] == "ready" && r["ready_main"].is_null() {
            r["ready_main"] = false.into();
        }
        // What a successor takes, if this build has to wait past a handover.
        let mut waiting = r.clone();
        // Persist intent before tree make. If its reply or the process is
        // lost, recovery looks up this build's user with tree list.
        r["taking_tree"] = true.into();
        self.save(h.as_ref(), &mut d).await?;
        let r = &mut d.value;
        // One choice of the checks program for the whole build.
        let mut landed = if r["repo"]
            .as_str()
            .is_some_and(|repo| self.lane.cfg.is_judge(repo))
        {
            self.landed_checks(rows())
        } else {
            Vec::new()
        };
        drop(history);
        self.reserve_checkout(id, main_guard);
        // Pin both the live policy and its input once, after winning a slot.
        // A follower, a requeued build and a replacement host inherit the choice.
        if choose_main {
            let (lane, input, stop) = (self.lane.clone(), r.clone(), cancel.clone());
            let pin = self
                .blocking(self.writing(r)?, move || lane.ready_main(&input, &stop))
                .await??;
            if !pin.is_string() {
                // A Batch tip stays on the head-only path.
                waiting.as_object_mut().unwrap().remove("gate_place");
                r.as_object_mut().unwrap().remove("gate_place");
            }
            waiting["ready_main"] = pin.clone();
            r["ready_main"] = pin;
            self.save_sure(h.as_ref(), &mut d).await?;
        }
        let prepared = self
            .prepare_stated(h.as_ref(), &mut d, &landed, cancel)
            .await?;
        self.note_opening(h.as_ref(), &mut d).await;
        let mut job = match prepared {
            Ok(job) => job,
            Err(error) => {
                let error = self.not_prepared(h.as_ref(), &mut d, waiting, None, error, cancel);
                return Err(error.await?);
            }
        };
        let r = &mut d.value;
        let mut tree_key = job.tree_key.clone();
        if let Some(whole) = &job.whole
            && crate::lane::compile::kept_repository(asked_body(&r["asked"]))
            && let Some(host) = self
                .checked_compile_host(h.as_ref(), r, &job.recipe, &whole.steps)
                .await?
        {
            r["checked_base"] = job.checked_base.clone().into();
            r["recipe_rev"] = job.meta.recipe_rev.into();
            self.phase(h.as_ref(), &mut d, "cleanup").await?;
            ensure!(
                self.free_owned(h.as_ref(), id).await?,
                "checkout still in use"
            );
            drop(slot);
            return self
                .queue_compile_on(h.as_ref(), &mut d, &host, cancel)
                .await;
        }
        if r["unit"] == "release" {
            r["packed"] = job.packed.clone();
        }
        if matches!(field(r, "purpose")?, "release" | "artifact") {
            r["version"] = job.version.clone().into();
        }
        if let Some(stamp) = &job.stamp {
            r["stamp"] = stamp.clone().into();
        }
        if let Some(files) = &job.files {
            r["files"] = json!(files);
        }
        if let Some(kit) = &job.kit {
            r["kit"] = kit.clone();
        }
        r["recipe_rev"] = job.meta.recipe_rev.into();
        deadline::progress(h.as_ref(), r, "admission");
        if let Some(base) = &job.meta.base {
            r["base"] = base.clone().into();
        }
        if let Some(base) = &job.meta.base_sha {
            r["base_sha"] = base.clone().into();
        }
        r["work_key"] = job.work_key.clone().into();
        r["checked_base"] = job.checked_base.clone().into();
        if r["purpose"] == "gate" || r["ready_main"].is_string() {
            r["gate_place"] = (!tree_key.ends_with("=gate")).into();
        }
        if let Some(k) = job.ready_key.as_ref() {
            r["ready_key"] = k.clone().into();
        }
        if let Some(whole) = &job.whole {
            if job.gate_plan.is_none() {
                r["test_plan"] = whole.test_plan.clone();
            }
            if let Some(base) = &whole.compared {
                r["compared"] = base.clone().into();
            }
        }
        if let Some(plan) = &job.gate_plan {
            r["gate_plan"] = plan.clone();
        }
        if let Some(plan) = &job.main_plan {
            r["main_plan"] = plan.clone();
        }
        r["planned"] = json!(job.recipe.steps.iter().map(|s| &s.name).collect::<Vec<_>>());
        let name = job.identity.key();
        r["fingerprint"] = name.clone().into();
        self.save_sure(h.as_ref(), &mut d).await?;
        // A follower holds no execution permit. In particular, it can
        // wait for a fresh build queued behind it on a single-slot lane.
        // A leader keeps its own: with the checkout it would hold up a gate.
        let mut slot = Some(slot);
        let mut released = false;
        let mut suspended = None;
        let mut freed = true;
        let mut passed = Vec::new();
        let landed_work = listed!(self, hub, &mut d, cancel, self.landed_work(hub, &d.value));
        let answer = if let Some(leader) = landed_work {
            Some((leader, ReuseKind::Pass))
        } else {
            let input = d.value.clone();
            let admitted = admit_while(
                Some(self),
                h.as_ref(),
                &input,
                &name,
                cancel,
                &self.shutdown,
                async {
                    self.phase(h.as_ref(), &mut d, "cleanup").await?;
                    ensure!(
                        self.free(h.as_ref(), &tree_key, &d.value).await?,
                        "an earlier command may still run in the checkout"
                    );
                    self.phase(h.as_ref(), &mut d, "admission").await?;
                    drop(slot.take());
                    suspended = deadline::suspend();
                    released = true;
                    Ok(())
                },
            )
            .await?;
            match admitted {
                Admitted::Lead(steps) => {
                    passed = steps;
                    None
                }
                Admitted::Answer(leader, how) => {
                    drop(suspended.take());
                    // The leader packed the same builds, and one can be replaced since.
                    if listed!(self, hub, &mut d, cancel, self.repacks(hub, &d.value)) {
                        let again = self.queue_again(h.as_ref(), &mut d, waiting, None);
                        return Err(again.await?);
                    }
                    Some((*leader, how))
                }
                Admitted::Successor => {
                    // The tree is free. Queue the build as it was claimed.
                    drop(suspended.take());
                    return self.leave_queued(h.as_ref(), &d, waiting, None).await;
                }
            }
        };
        let r = &d.value;
        let summary = if let Some((leader, how)) = answer {
            let mut own = crate::driver::start(
                &job.meta,
                self.lane.exec.as_ref(),
                &job.opts.log_dir,
                BuildStatus::Running,
            );
            own.started_at = field(r, "started_at")?.into();
            let mut answer = admit::answer(own, &leader, how, h.clock().now());
            answer.base_sha = job.meta.base_sha.clone();
            answer.checkout_sha = Some(job.checkout.clone());
            answer.tree = Some(job.tree.clone());
            answer
        } else {
            // If a leader did not run, take a new checkout and verify
            // the inputs again before acting on its vacated claim.
            let _slot = match slot.take() {
                Some(slot) => slot,
                None => {
                    let mut row = Row::of(&mut d);
                    let both = self
                        .wait_for_build(
                            h.as_ref(),
                            &mut row,
                            asked,
                            cancel,
                            self.none_starts(),
                            None,
                        )
                        .await?;
                    // A stop can have come as the place was given, or comes in the next lines.
                    let both = both.filter(|_| !self.starts_none());
                    if both.is_some() {
                        drop(suspended.take());
                    }
                    self.settle_done(h.as_ref(), id, &mut row).await?;
                    waits_no_more(&mut d.value);
                    let Some(both) = both.filter(|_| !self.starts_none()) else {
                        // No place is given here any more. The next start takes it from the
                        // queue. What closed the places can be a hub that is away. The
                        // checkout went with the place, so a fault of tree must not end it.
                        // This job ends with it: here it would never start.
                        drop(suspended.take());
                        return self
                            .leave_queued(h.as_ref(), &d, waiting, Some(name.as_str()))
                            .await;
                    };
                    self.reserve_checkout(id, both.0);
                    both.1
                }
            };
            if released {
                self.phase(h.as_ref(), &mut d, deadline::CHECKOUT).await?;
                // The files of a program can have gone in the meantime. Then another one
                // judges, and the inputs are no longer the same.
                landed.retain(|program| self.lane.has_checks(program));
                let prepared = self
                    .prepare_stated(h.as_ref(), &mut d, &landed, cancel)
                    .await?;
                self.note_opening(h.as_ref(), &mut d).await;
                let r = &d.value;
                job = match prepared {
                    Ok(job) => job,
                    Err(error) => {
                        let claim = Some(name.as_str());
                        let error =
                            self.not_prepared(h.as_ref(), &mut d, waiting, claim, error, cancel);
                        return Err(error.await?);
                    }
                };
                // `fresh` replaced a package, and the new one is here already.
                if r["unit"] == "release" && r["packed"] != job.packed {
                    let claim = Some(name.as_str());
                    let again = self.queue_again(h.as_ref(), &mut d, waiting, claim);
                    return Err(again.await?);
                }
                ensure!(
                    job.identity.key() == name,
                    "build inputs changed while waiting"
                );
                tree_key = job.tree_key.clone();
            }
            job.opts.prior_passes = passed;
            let r = &d.value;
            if job.opts.rust_seed_gib.is_some() {
                let (lane, stop) = (self.lane.clone(), cancel.clone());
                let seeded = self.blocking(self.writing(r)?, move || {
                    lane.seed_rust(&mut job, &stop).map(|()| job)
                });
                job = seeded.await??;
            }
            if let Some(offer) = self.lane.share_gate(r, &job) {
                self.slots.share(r, offer);
            }
            let usual = progress::median(passes.iter().map(|doc| &doc.value), r, true);
            let result = self
                .execute(h.clone(), &mut d, job, usual, cancel.clone())
                .await;
            // It is on the disk, whatever becomes of the result.
            if self.lane.has_met(id) {
                self.faults.notify_one();
            }
            let result = result?;
            self.phase(h.as_ref(), &mut d, "cleanup").await?;
            freed = self.free(h.as_ref(), &tree_key, &d.value).await?;
            released = true;
            result
        };
        if !released {
            // Immediate reuse still needs its slot to start cleanup during a takeover.
            self.phase(h.as_ref(), &mut d, "cleanup").await?;
            freed = self.free(h.as_ref(), &tree_key, &d.value).await?;
        }
        drop(slot);
        if freed {
            d.value.as_object_mut().unwrap().remove("taking_tree");
        }
        self.complete(h.as_ref(), d, summary, cancel).await
    }

    pub(super) async fn complete(
        &self,
        h: &dyn Hub,
        mut d: Doc,
        summary: Summary,
        cancel: &Cancel,
    ) -> Result<()> {
        let id = field(&d.value, "id")?.to_owned();
        let r = &mut d.value;
        // While it ran this was the count of the steps to run.
        r.as_object_mut().unwrap().remove("total_steps");
        // Reused builds must preserve the producer's exact `steps` (`artifacts` and
        // `artifacts_total`) so legacy builds without `@artifacts.txt` are not cut and
        // `req.builder.gate` still sees matching step records after a live setting change.
        let artifacts_listed = if summary.reused.is_some() {
            usize::MAX
        } else {
            self.lane.artifacts_listed.get()
        };
        let mut portable = crate::summary::bounded_with(&summary, artifacts_listed);
        portable.started_at = field(r, "started_at")?.to_owned();
        portable.ended_at = Some(utc_stamp(h.clock().now()));
        portable.tests = Default::default();
        let portable = serde_json::to_value(portable)?;
        r.as_object_mut()
            .unwrap()
            .extend(portable.as_object().unwrap().clone());
        r.as_object_mut().unwrap().remove("admission");
        if cancel.is_cancelled() {
            // A landing's package that was whole before a newer one stopped the build is kept.
            let whole = r["status"] == "pass"
                && self
                    .insist(h, &id, || self.stopped_for(h, r))
                    .await?
                    .is_some();
            if !whole {
                return self.conclude(h, d, Some("ended")).await;
            }
        }
        if h.host().is_some() && r["status"] == "pass" && r["purpose"] == "artifact" {
            r["package_present"] = self.has_package(work(r)).into();
        }
        if r["status"] == "pass"
            && let Some(t) = request::handoff(asked_body(&r["asked"]))
        {
            r["test"] = t;
        }
        if !judged(r) && r["reason"].is_null() {
            r["reason"] = summary
                .not_run_reason()
                .unwrap_or_else(|| "build stopped".into())
                .into();
        }
        self.conclude(h, d, None).await
    }

    /// The programs of `units/checks` that passed as landed and are here, the newest last.
    pub(super) fn landed_checks<'a>(
        &self,
        rows: impl Iterator<Item = &'a Value> + Clone,
    ) -> Vec<crate::lane::Landed> {
        let Some(judge) = self.lane.cfg.judge_repository.as_deref() else {
            return Vec::new();
        };
        let judge = json!({"repo": judge});
        let (os, arch) = (self.lane.exec.platform(), self.lane.arch.as_str());
        let host = &self.lane.cfg.host;
        let here = |r: &&Value| package_available(rows.clone(), r, &judge, host, os.as_str(), arch);
        let mut found: Vec<_> = rows.clone().filter(here).collect();
        // The ids begin with the time of the ask.
        found.sort_by_key(|r| r["id"].as_str());
        let landed = found.into_iter();
        landed
            .filter_map(|r| self.lane.landed_checks(r, work(r)))
            .collect()
    }

    /// [`Self::prepare`], with each part that begins stated in the build's record. The outer
    /// error is the hub's.
    async fn prepare_stated(
        &self,
        h: &dyn Hub,
        d: &mut Doc,
        landed: &[crate::lane::Landed],
        cancel: &Cancel,
    ) -> Result<Result<Prepared>> {
        let input = d.value.clone();
        let id = field(&input, "id")?;
        let (told, mut parts) = tokio::sync::mpsc::unbounded_channel();
        let work = self.prepare_told(h, &input, landed, cancel, told);
        tokio::pin!(work);
        let mut row = Row::of(d);
        let prepared = loop {
            tokio::select! {
                biased;
                prepared = &mut work => break prepared,
                Some(mut part) = parts.recv() => {
                    // The hub can be slower than the parts.
                    while let Ok(next) = parts.try_recv() {
                        part = next;
                    }
                    self.state(h, &mut row, |r| {
                        deadline::progress(h, r, &part.phase);
                        match part.waits_for {
                            Some(reason) => r["reason"] = reason.into(),
                            None => drop(r.as_object_mut().unwrap().remove("reason")),
                        }
                    })
                    .await;
                }
            }
        };
        self.settle_done(h, id, &mut row).await?;
        // The last part may not have been stated. The next write clears this.
        row.doc.value.as_object_mut().unwrap().remove("reason");
        Ok(prepared)
    }

    #[cfg(test)]
    pub(super) async fn prepare(
        &self,
        h: &dyn Hub,
        r: &Value,
        landed: &[crate::lane::Landed],
        cancel: &Cancel,
    ) -> Result<Prepared> {
        let (told, _) = tokio::sync::mpsc::unbounded_channel();
        self.prepare_told(h, r, landed, cancel, told).await
    }

    async fn prepare_told(
        &self,
        h: &dyn Hub,
        r: &Value,
        landed: &[crate::lane::Landed],
        cancel: &Cancel,
        told: tokio::sync::mpsc::UnboundedSender<Part>,
    ) -> Result<Prepared> {
        let reader = self
            .reserved
            .lock()
            .unwrap()
            .get(field(r, "id")?)
            .is_some_and(queue::Hold::reader);
        self.free_kept(h, Some(&owner::place(r))).await;
        let lane = self.lane.clone();
        let (input, landed, stop) = (r.clone(), landed.to_vec(), cancel.clone());
        let writing = self.writing(r)?;
        let tell = told.clone();
        let job = self
            .blocking(writing, move || {
                let told = |part: &str| drop(tell.send(Part::new(part)));
                lane.prepare_as(&input, &landed, &stop, reader, &told)
            })
            .await??;
        if r["unit"] == "release" {
            return self.prepare_packages(h, r, job, cancel, &told).await;
        }
        Ok(job)
    }

    /// Note in the build's record which opening of its task's place it was given here, and how
    /// far EVT was by then: only an event after that can be the end of this opening. The next
    /// write of the record saves it. The place of a build that ends before that may be left to
    /// the operator.
    pub(super) async fn note_opening(&self, h: &dyn Hub, d: &mut Doc) {
        let id = d.value["id"].as_str().unwrap_or_default().to_owned();
        let host = self.lane.cfg.host.as_str();
        let Some(opening) = self.lane.opening_of(&id) else {
            return;
        };
        // The first look proves the most.
        if d.value["openings"][host]["id"] == opening {
            return;
        }
        let state = self.insist(h, &id, || async { Ok(h.stream_state(landing::EVT).await?) });
        match state.await {
            Ok(evt) => {
                d.value["openings"][host] = json!({"id":opening,"evt":evt.created,"seen":evt.last});
            }
            Err(error) => {
                tracing::warn!(%id, %error, "the opening of the build's place is not known");
            }
        }
    }

    /// Save the openings of a build that ends with an error, and so writes `d` no more. An
    /// answer that is lost does not count as a write of somebody else.
    pub(super) async fn save_openings(&self, h: &dyn Hub, d: &Doc) {
        let (id, openings) = (
            d.value["id"].as_str().unwrap_or_default(),
            &d.value["openings"],
        );
        if openings.is_null() {
            return;
        }
        let saved = self.insist(h, id, || async {
            let mut now = get(h, id).await?;
            if now.value["openings"] == *openings {
                return Ok(());
            }
            ensure!(now.revision == d.revision, "the build has another owner");
            now.value["openings"] = openings.clone();
            h.doc_update(&now.name, now.value, now.revision).await?;
            Ok(())
        });
        if let Err(error) = saved.await {
            tracing::warn!(%id, %error, "the opening of the build's place is not saved");
        }
    }

    pub(super) fn reserve_checkout(&self, id: &str, checkout: Option<queue::Hold>) {
        if let Some(held) = checkout {
            self.reserved.lock().unwrap().insert(id.into(), held);
        }
    }

    pub(super) fn returned(&self, id: &str, outcome: Outcome) -> bool {
        if outcome != Outcome::Kept {
            self.reserved.lock().unwrap().remove(id);
        }
        outcome == Outcome::Freed
    }

    pub(super) fn writing(&self, r: &Value) -> Result<queue::Hold> {
        self.slots
            .writer(field(r, "id")?, Some(queue::tree(r)))
            .context("build already has a writer")
    }
}

/// Wait for a cancel that may have come already.
pub(super) async fn cancelled(cancel: &Cancel) {
    let stop = Arc::new(tokio::sync::Notify::new());
    let wake = stop.clone();
    let _hook = cancel.hook(move || wake.notify_one());
    stop.notified().await;
}

/// A part of the preparation that begins.
#[derive(Debug, PartialEq)]
pub(super) struct Part {
    pub(super) phase: String,
    /// What keeps it from going on.
    pub(super) waits_for: Option<String>,
}

impl Part {
    pub(super) fn new(phase: &str) -> Self {
        Self {
            phase: phase.into(),
            waits_for: None,
        }
    }
}

/// How a build stands to the others of its fingerprint.
#[derive(Debug)]
pub(super) enum Admitted {
    /// It does the work itself.
    Lead(Vec<StepSummary>),
    /// Another build's result answers it.
    Answer(Box<Summary>, ReuseKind),
    /// The service stops, and the build it waits for is left to the successor.
    /// Its tree was released.
    Successor,
}

/// One revision arbitrates the decision for a fingerprint. Follow only
/// the work record, even when the statement that led here was reused.
#[cfg(test)]
pub(super) async fn admit_work(
    h: &dyn Hub,
    r: &Value,
    name: &str,
    cancel: &Cancel,
) -> Result<Option<(Summary, ReuseKind)>> {
    let running = Cancel::default();
    match admit_while(None, h, r, name, cancel, &running, async { Ok(()) }).await? {
        Admitted::Lead(_) => Ok(None),
        Admitted::Answer(leader, how) => Ok(Some((*leader, how))),
        Admitted::Successor => bail!("left to a successor"),
    }
}

pub(super) async fn admit_while(
    worker: Option<&Worker>,
    h: &dyn Hub,
    r: &Value,
    name: &str,
    cancel: &Cancel,
    shutdown: &Cancel,
    release: impl std::future::Future<Output = Result<()>>,
) -> Result<Admitted> {
    let mut release = Some(release);
    let b = asked_body(&r["asked"]);
    if (b["measurement"] == true || b["cold"] == true) && r["replaces"].is_null() {
        return Ok(Admitted::Lead(Vec::new()));
    }
    let id = field(r, "id")?;
    // A build that a peer took over from here does other work now: the host is one of its
    // inputs.
    let here = r["host"].as_str().unwrap_or_default();
    let moved = |other: &Value| other["host"] != here && had(other, here);
    let mut attached = None;
    let stopped = Arc::new(tokio::sync::Notify::new());
    let wake = stopped.clone();
    let _hook = cancel.hook(move || wake.notify_one());
    loop {
        ensure!(!cancel.is_cancelled(), "ended");
        let mut claim = json!({"id":id});
        let mut passed = Vec::new();
        let write = if let Some(current) = h.doc_get(name).await? {
            let leader = field(&current.value, "id")?;
            if leader == id {
                let passed =
                    serde_json::from_value(current.value["passed"].clone()).unwrap_or_default();
                return Ok(Admitted::Lead(passed));
            }
            let mut d = get(h, leader).await?;
            let mut seen = std::collections::BTreeSet::new();
            while let Some(next) = d.value["replaced"]["by"].as_str()
                && next != id
                && d.value["replaced"]["ready_run"].is_null()
            {
                crate::build::check_build_id(next)?;
                ensure!(seen.insert(next.to_owned()), "invalid replacement chain");
                if let Some(free) = release.take() {
                    free.await?;
                }
                let mut watch = h.doc_watch(&key(next)).await?;
                tokio::select! {
                    biased;
                    _=stopped.notified()=>bail!("ended"),
                    v=watch.next()=>d=v.context("replacement disappeared")??,
                    _=cancelled(shutdown)=>match h.doc_get(&key(next)).await? {
                        Some(written)=>d=written,
                        None=>return Ok(Admitted::Successor)
                    }
                }
            }
            if pending(&d.value)
                && !moved(&d.value)
                && (d.value["fingerprint"].is_null() || d.value["fingerprint"] == name)
            {
                // Give the leader priority before releasing the follower's place.
                let _priority = match worker {
                    Some(worker) if is_gate(r) && !is_gate(&d.value) => {
                        Some(worker.attach_gate(field(&d.value, "id")?))
                    }
                    _ => None,
                };
                if let Some(free) = release.take() {
                    free.await?;
                }
                attached = Some(d.name.clone());
                let mut watch = h.doc_watch(&d.name).await?;
                // With other inputs than before, as a release that is queued again, it may
                // lead this work no more: read the claim again.
                let inputs = d.value["fingerprint"].clone();
                while pending(&d.value) && d.value["fingerprint"] == inputs && !moved(&d.value) {
                    // A running leader ends by itself. A queued one starts only
                    // under the successor, which waits for this build to let go.
                    // One read decides both: a stop after it still wakes the wait.
                    let stopping = shutdown.is_cancelled();
                    if stopping && d.value["status"] == "queued" {
                        return Ok(Admitted::Successor);
                    }
                    tokio::select! {
                        v=watch.next()=>d=v.context("work record disappeared")??,
                        _=stopped.notified()=>bail!("ended"),
                        _=cancelled(shutdown), if !stopping=>{
                            d=h.doc_get(&d.name).await?.context("work record disappeared")?;
                        }
                    }
                }
                continue;
            }
            if d.value["fingerprint"] == name
                && d.value["replaced"].is_null()
                && r["replaces"].is_null()
                && d.value["removed"] != true
            {
                if retryable_result(&d.value) {
                    if r["purpose"] == "ready" && !pending(&d.value) {
                        passed = ready_passes(&d.value);
                        if !passed.is_empty() {
                            claim["passed"] = json!(passed);
                        }
                    }
                } else if judged(&d.value) {
                    let how = if attached.as_ref() == Some(&d.name) {
                        ReuseKind::Attached
                    } else {
                        ReuseKind::Pass
                    };
                    return Ok(Admitted::Answer(serde_json::from_value(d.value)?, how));
                }
            }
            h.doc_update(name, claim, current.revision).await
        } else {
            h.doc_create(name, claim).await
        };
        match write {
            Ok(_) => return Ok(Admitted::Lead(passed)),
            Err(HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

// Unsupported requests have a durable answer but consume no queue or tree slot.
pub(super) fn unsupported(h: &dyn Hub, r: &mut Value) {
    let b = asked_body(&r["asked"]);
    let os = b.get("platform").unwrap_or(&r["platform"]).clone();
    let cpu = b["arch"]
        .as_str()
        .unwrap_or(if os == "macos" { "aarch64" } else { "x86_64" })
        .to_owned();
    r["platform"] = os;
    r["arch"] = cpu.into();
    not_run(h, r, "no eligible builder", Some("no-builder"));
}
