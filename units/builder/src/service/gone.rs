//! Ways past work that no builder will end by itself (hgl-ai#4310): a build of a builder
//! that does not come back, one that its own builder lost, and a landed artifact that no
//! builder has taken yet.
use super::*;

/// The entry of a build in `active` that is no job's. A dispatch of it does nothing, and an
/// `end` waits for it as for a job.
struct Reserved<'a> {
    worker: &'a Worker,
    id: String,
}

pub(super) const STOPS: &str =
    "this builder stops, and another process of its host runs the build: ask again";

impl Drop for Reserved<'_> {
    fn drop(&mut self) {
        self.worker.active.lock().unwrap().remove(&self.id);
        self.worker.finished.send_replace(());
    }
}

/// End the pending `r` for the builder of `host`, which is gone. It then names that builder
/// in `away`, so that `again` places the build anew.
fn end_as_gone(h: &dyn Hub, r: &mut Value, host: &str) {
    cut_short(r);
    r["away"] = host.into();
    let why = format!("ended: the builder of {host} is retired or removed");
    not_run(h, r, &why, Some("ended"));
    fixed::finish(r);
}

impl Worker {
    /// Whether the builder of `host` will not come back: it is retired, or the host file
    /// has it no more. Its sign of life outweighs both. With one hub identity for all
    /// builders there is neither a list of them nor a sign, so only `retired` counts.
    pub(super) async fn is_gone(&self, h: &dyn Hub, host: &str) -> Result<bool> {
        let cfg = &self.lane.cfg;
        if host == cfg.host {
            return Ok(false);
        }
        let known = h.host().is_none() || cfg.peers.contains_key(host);
        if known && routing::control(h, host).await? != "retired" {
            return Ok(false);
        }
        let now = alive::hub_now(h, &cfg.host).await?;
        Ok(!alive::seen(h, host, now).await?.answers)
    }

    /// Whether `again` places the ended build `r` as a new ask: no builder had it, or the
    /// one that had it is gone.
    pub(super) async fn placed_anew(&self, h: &dyn Hub, r: &Value) -> Result<bool> {
        Ok(place_retry(r)
            || (r["status"] == "not-run"
                && (r["purpose"] == "ready" || superseded::by_author(r))
                && self.lane.cfg.waits.get().ready_placement
                && !routing::ready::pinned(h, &r["asked"]["request"]).await?)
            || r["status"] == "not-run" && self.is_gone(h, field(r, "host")?).await?)
    }

    /// Refuse to act for the builder of `host` unless it is gone.
    async fn check_gone(&self, h: &dyn Hub, host: &str) -> Result<()> {
        ensure!(
            self.is_gone(h, host).await?,
            "the builder of {host} has this build: ask there, or, if it will not come back, \
             run `hgl-ai build override retire {host} --reason TEXT` first"
        );
        Ok(())
    }

    /// `end` of the build `id` of another builder, which is gone and so cannot do it. An
    /// end that is written is never answered as refused, so this waits for the hub. `why`: the
    /// operator's reason.
    pub(super) async fn end_of_gone(
        &self,
        h: &dyn Hub,
        id: &str,
        why: Option<&str>,
    ) -> Result<Doc> {
        self.insist(h, id, || Box::pin(self.try_end_of_gone(h, id, why)))
            .await
    }

    async fn try_end_of_gone(&self, h: &dyn Hub, id: &str, why: Option<&str>) -> Result<Doc> {
        loop {
            let d = get(h, id).await?;
            // Written by an earlier try, whose answer was lost. The builder may be back.
            if unplaced(&d.value) {
                break;
            }
            // Again before each write: it follows the read of the revision that it is for,
            // so a builder that comes back and goes on with its build makes it fail.
            let host = field(&d.value, "host")?.to_owned();
            self.check_gone(h, &host).await?;
            if !pending(&d.value) {
                break;
            }
            let mut r = d.value;
            end_as_gone(h, &mut r, &host);
            if let Some(why) = why {
                self.end_for(h, &mut r, why);
            }
            match h.doc_update(&d.name, r, d.revision).await {
                Ok(_) => break,
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
        self.try_publish_ended(h, id).await
    }

    /// Finish the publication of the build `id`, which has ended without a builder. Any
    /// builder can.
    pub(super) async fn publish_ended(&self, h: &dyn Hub, id: &str) -> Result<Doc> {
        self.insist(h, id, || Box::pin(self.try_publish_ended(h, id)))
            .await
    }

    pub(super) async fn try_publish_ended(&self, h: &dyn Hub, id: &str) -> Result<Doc> {
        let d = get(h, id).await?;
        // A builder that answers tells of its own end.
        if authors::owed_elsewhere(&d.value, &self.lane.cfg.host)
            && !self.acts_for(h, &d.value).await?
        {
            return Ok(d);
        }
        tell(h, &d.value, &self.lane).await?;
        self.artifact_ended(h, id).await?;
        get(h, id).await
    }

    /// Take the place of a job for the build `id`, so that none starts meanwhile. `None`:
    /// a job has it.
    fn reserve(&self, id: &str) -> Option<Reserved<'_>> {
        let mut active = self.active.lock().unwrap();
        if active.contains_key(id) {
            return None;
        }
        active.insert(id.to_owned(), Cancel::default());
        Some(Reserved {
            worker: self,
            id: id.to_owned(),
        })
    }

    /// End a pending build of this builder that no job here runs: its last write failed,
    /// or a start could not end it. `None`: a job has it after all, or something else wrote
    /// its record, so the caller looks again.
    pub(super) async fn end_lost(&self, h: &dyn Hub, id: &str) -> Result<Option<Doc>> {
        let mut finished = self.finished.subscribe();
        let Some(_reserved) = self.reserve(id) else {
            return Ok(None);
        };
        // While another process of this host runs it, only that one may end it. If it puts
        // the build back in the queue, the reservation keeps it from starting here.
        let beside = self.held_beside(id);
        if beside {
            ensure!(!self.fenced.is_cancelled(), "successor took over");
            ensure!(!self.ending.is_cancelled() && self.follows_beside(), STOPS);
            tokio::select! {
                biased;
                () = self.ended_running() => bail!(STOPS),
                () = cancelled(&self.fenced) => bail!("successor took over"),
                asked = self.insist(h, id, || self.ask_end(h, id, None)) => asked?,
            }
        }
        while self.held_beside(id) {
            ensure!(self.follows_beside(), STOPS);
            tokio::select! {
                changed = finished.changed() => changed?,
                // A second stop waits neither for the hub nor for the other process.
                () = self.ended_running() => bail!(STOPS),
                () = cancelled(&self.fenced) => bail!("successor took over"),
            }
        }
        let end = self.insist(h, id, || async {
            // Here too the hub can be away. A dispatch that came meanwhile did nothing, so
            // a build left queued now would have no job.
            ensure!(self.leads(h).await?, "successor took over");
            let mut d = get(h, id).await?;
            if !pending(&d.value) {
                // Another builder that has taken the end since tells of it.
                if d.value["host"] != self.lane.cfg.host {
                    return Ok(());
                }
                self.keep(h, &d.value).await;
                return publish(h, &d.value, &self.lane).await;
            }
            self.check_owner(&d.value)?;
            cut_short(&mut d.value);
            // The record first. A successor that has taken it has the checkout too, and
            // then this write fails. The row keeps `taking_tree` until the checkout is free.
            self.finish(h, d, Some("ended")).await
        });
        match end.await {
            Err(e) if matches!(e.downcast_ref(), Some(HubError::Conflict { .. })) => {
                return Ok(None);
            }
            ended => ended?,
        }
        // It has ended, so a hub that is away now must not refuse it.
        if beside {
            self.insist(h, id, || self.forget_end(h, id)).await?;
        }
        let d = self.insist(h, id, || get(h, id)).await?;
        if d.value["taking_tree"] == true {
            self.free_kept(h, Some(&owner::place(&d.value))).await;
        }
        self.insist(h, id, || get(h, id)).await.map(Some)
    }

    /// `end` of a landed artifact that has no build yet: it is elected to a builder and
    /// not submitted, such as a release that waits for its packages, or its builder was
    /// lost before it created the build. `None`: there is no such claim. It ends as one
    /// that no builder had, so `again` places it anew.
    pub(super) async fn end_claim(&self, h: &Bus, id: &str) -> Result<Option<Doc>> {
        crate::build::check_build_id(id)?;
        self.insist(h.as_ref(), id, || Box::pin(self.try_end_claim(h, id)))
            .await
    }

    async fn try_end_claim(&self, h: &Bus, id: &str) -> Result<Option<Doc>> {
        let name = landing::claim_doc(id);
        loop {
            let Some(mut claim) = h.doc_get(&name).await? else {
                return Ok(None);
            };
            let asked = claim.value["asked"].clone();
            let issue = claim.value["landing"].as_u64().context("missing landing")?;
            let submission = claim.value["submission"].clone();
            if submission.is_null() {
                let b = asked_body(&asked);
                let mut r = self.initial(h.as_ref(), id, asked.clone());
                r["landing"] = issue.into();
                for k in ["platform", "arch"] {
                    r[k] = b[k].clone();
                }
                r["away"] = claim.value["host"].clone();
                not_run(
                    h.as_ref(),
                    &mut r,
                    "ended before a builder took it",
                    Some("ended"),
                );
                landing::assign(&mut claim, &self.lane.cfg.host);
                claim.value["unsupported"] = true.into();
                claim.value["submission"] = r;
                match h.doc_update(&name, claim.value, claim.revision).await {
                    Ok(_) | Err(HubError::Conflict { .. }) => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            let host = field(&submission, "host")?.to_owned();
            if host != self.lane.cfg.host
                && !unplaced(&submission)
                && h.doc_get(&key(id)).await?.is_none()
            {
                self.check_gone(h.as_ref(), &host).await?;
                let mut r = submission;
                end_as_gone(h.as_ref(), &mut r, &host);
                // The first to create the build decides. The owner may be back: then it
                // is a build, or the owner finds this end.
                match h.doc_create(&key(id), r).await {
                    Ok(_) | Err(HubError::Conflict { .. }) => {}
                    Err(e) => return Err(e.into()),
                }
            }
            // What is submitted meanwhile is a build, and ends as one.
            self.submit_owned(h.clone(), &name, &asked, issue).await?;
            let ended = h.doc_get(&key(id)).await?;
            if ended.as_ref().is_some_and(|d| unplaced(&d.value)) {
                // An earlier try may have published it and stopped before this.
                self.artifact_ended(h.as_ref(), id).await?;
            }
            return Ok(ended);
        }
    }
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn gone_main_keeps_skip_and_stop_reasons() {
    let (_, h) = super::tests::hub();
    let mut r: Value = serde_json::from_str(include_str!(
        "../../../../contracts/builder/doc.builder.build.v5.examples/ok/main.json"
    ))
    .unwrap();
    r["status"] = "running".into();
    r["steps"] = json!([{"name":"nightly","status":"skipped","trigger_skip":"trigger-mismatch"},
                        {"name":"compile","status":"running"}]);
    fixed::normalize(&mut r);
    assert!(r["steps"][0]["reason"].is_string());
    assert_eq!(r["steps"][1]["status"], "running");
    let examples = crate::examples::Examples::new();
    let mut contracts = Contracts::open(&examples.roots()).unwrap();
    assert_eq!(
        contracts.check("doc.builder.build.v5", &r),
        Vec::<String>::new(),
        "{r}"
    );
    end_as_gone(h.as_ref(), &mut r, "build-a");
    assert_eq!(r["steps"][1]["status"], "stopped");
    assert!(r["steps"][1]["reason"].is_string());
    assert_eq!(
        contracts.check("doc.builder.build.v5", &r),
        Vec::<String>::new(),
        "{r}"
    );
}
