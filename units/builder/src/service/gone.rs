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

impl Drop for Reserved<'_> {
    fn drop(&mut self) {
        self.worker.active.lock().unwrap().remove(&self.id);
        self.worker.finished.send_replace(());
    }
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
        Ok(
            place_retry(r)
                || r["status"] == "not-run" && self.is_gone(h, field(r, "host")?).await?,
        )
    }

    /// `end` of a build of another builder, which is gone and so cannot do it. The record
    /// then names that builder in `away`, so that `again` places the build anew.
    pub(super) async fn end_of_gone(&self, h: &dyn Hub, mut d: Doc) -> Result<Doc> {
        let host = field(&d.value, "host")?.to_owned();
        ensure!(
            self.is_gone(h, &host).await?,
            "the builder of {host} has this build: ask there, or, if it will not come back, \
             run `hgl-ai build override retire {host} --reason TEXT` first"
        );
        while pending(&d.value) {
            let r = &mut d.value;
            cut_short(r);
            r["away"] = host.clone().into();
            let why = format!("ended: the builder of {host} is retired or removed");
            not_run(h, r, &why, Some("ended"));
            match h.doc_update(&d.name, d.value.clone(), d.revision).await {
                Ok(_) => {}
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
            d = h.doc_get(&d.name).await?.context("lost build record")?;
        }
        self.publish_ended(h, d).await
    }

    /// The end is written, so a hub that does not take the event must not refuse it.
    async fn publish_ended(&self, h: &dyn Hub, d: Doc) -> Result<Doc> {
        let id = field(&d.value, "id")?;
        self.insist(h, id, || publish(h, &d.value)).await?;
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
        let Some(_reserved) = self.reserve(id) else {
            return Ok(None);
        };
        ensure!(self.leads(h).await?, "successor took over");
        let end = self.insist(h, id, || async {
            let mut d = get(h, id).await?;
            if !pending(&d.value) {
                self.kept.add(&d.value);
                return publish(h, &d.value).await;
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
        let d = get(h, id).await?;
        if d.value["taking_tree"] == true {
            self.free_kept(h, Some(&owner::place(&d.value))).await;
        }
        get(h, id).await.map(Some)
    }

    /// `end` of a landed artifact that is elected to a builder and not submitted, such as
    /// a release that waits for its packages. `None`: there is no such claim. It ends as
    /// one that no builder had, so `again` places it anew.
    pub(super) async fn end_claim(&self, h: &Bus, id: &str) -> Result<Option<Doc>> {
        crate::build::check_build_id(id)?;
        let name = landing::claim_doc(id);
        loop {
            let Some(mut claim) = h.doc_get(&name).await? else {
                return Ok(None);
            };
            let asked = claim.value["asked"].clone();
            let issue = claim.value["landing"].as_u64().context("missing landing")?;
            if claim.value["submission"].is_null() {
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
                claim.value["host"] = self.lane.cfg.host.clone().into();
                claim.value["unsupported"] = true.into();
                claim.value["submission"] = r;
                match h.doc_update(&name, claim.value, claim.revision).await {
                    Ok(_) | Err(HubError::Conflict { .. }) => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            // What is submitted meanwhile is a build, and ends as one.
            self.submit_owned(h.clone(), &name, &asked, issue).await?;
            return Ok(h.doc_get(&key(id)).await?);
        }
    }
}
