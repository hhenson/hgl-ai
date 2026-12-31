//! Ways past a state of a builder that no build of its own ends (hgl-ai#4390): a former
//! command that is not proven gone, and a builder that is drained or retired. The kit may
//! give one request twice, so each way finds its own write by the request's id.
use super::*;
use hgl_ai_kit::hub::Revision;

/// Which request set aside the missing proof of the record `nonce`.
fn settled_doc(nonce: &str) -> String {
    format!("doc.builder.settled.{nonce}")
}

/// What the `retire` or `resume` of this id does, from the control record that it read:
/// its refusal; or the new state, the record before and its revision, and the revision
/// that it wrote, once another write replaces that.
fn plan_doc(request: &str) -> String {
    format!("doc.builder.steer.{request}")
}

/// Each writer of a control record calls this before it replaces the one at `revision`,
/// so that the override that wrote it still finds that it did.
pub(crate) async fn note_written(h: &dyn Hub, control: &Value, revision: u64) -> Result<()> {
    let Some(request) = control["override"].as_str() else {
        return Ok(());
    };
    let name = plan_doc(request);
    while let Some(mut plan) = h.doc_get(&name).await?
        && plan.value["revision"].is_null()
    {
        plan.value["revision"] = revision.into();
        match h.doc_update(&name, plan.value, plan.revision).await {
            Ok(_) => break,
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

impl Worker {
    /// `settle RECORD`: the record holds no checkout any more, and what it alone held is
    /// given back. The operator has made sure that the command is gone.
    pub(super) async fn set_aside(
        &self,
        h: &dyn Hub,
        m: &Message,
        item: &Value,
    ) -> Result<Changed> {
        let (nonce, host) = (field(item, "id")?, field(item, "host")?);
        ensure!(
            host == self.lane.cfg.host,
            "this is the builder of {}: address the request to {host}",
            self.lane.cfg.host
        );
        ensure!(
            crate::container::valid_nonce(nonce),
            "a record is named by its 32 hexadecimal digits"
        );
        let name = settled_doc(nonce);
        let own = json!({"host":host,"override":m.env.id});
        let (lane, id) = (self.lane.clone(), nonce.to_owned());
        let kept = tokio::task::spawn_blocking(move || lane.exec.keeps(&id)).await?;
        if kept.map_err(|e| anyhow::anyhow!(e.into_reason()))? {
            // Before the record goes: a second run finds nothing else of the first.
            self.insist(h, nonce, || owner::replace(h, &name, own.clone()))
                .await?;
            let (lane, id) = (self.lane.clone(), nonce.to_owned());
            tokio::task::spawn_blocking(move || lane.exec.set_aside(&id))
                .await?
                .map_err(|e| anyhow::anyhow!(e.into_reason()))?;
            self.reclaim_stages(None).await?;
            self.free_kept(h, None).await;
            // The end of a task may wait for its place.
            self.retry_landing.notify_one();
        } else {
            let last = self
                .insist(h, nonce, || async { Ok(h.doc_get(&name).await?) })
                .await?;
            ensure!(
                last.is_some_and(|d| d.value == own),
                "the builder of {host} keeps no record {nonce}: its command is proven gone, or \
                 it was set aside before"
            );
        }
        Ok(Changed {
            set_aside: vec![format!(
                "the proof that the command of record {nonce} has ended"
            )],
            ..Default::default()
        })
    }

    /// `retire HOST` and `resume HOST`, by any builder.
    pub(super) async fn set_control(
        &self,
        h: &dyn Hub,
        m: &Message,
        way: &str,
        host: &str,
    ) -> Result<Changed> {
        self.insist(h, host, || self.write_control(h, &m.env.id, way, host))
            .await
    }

    /// The request's plan fixes the revision that it may replace, or its refusal. So a
    /// request given again, also to another builder, never undoes a later decision, and
    /// has the answer of the first.
    async fn write_control(
        &self,
        h: &dyn Hub,
        request: &str,
        way: &str,
        host: &str,
    ) -> Result<Changed> {
        let (name, plan_name) = (format!("doc.builder.control.{host}"), plan_doc(request));
        // Before the plan: with no plan yet, no write of this request is in what it read.
        let old = h.doc_get(&name).await?;
        let plan = match h.doc_get(&plan_name).await? {
            Some(plan) => plan.value,
            None => {
                let plan = self.plan(h, way, host, old.as_ref()).await?;
                match h.doc_create(&plan_name, plan.clone()).await {
                    Ok(_) => plan,
                    // Another builder has the same request.
                    Err(HubError::Conflict { .. }) => {
                        h.doc_get(&plan_name).await?.context("no plan")?.value
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        };
        if let Some(why) = plan["refused"].as_str() {
            bail!("{why}");
        }
        let next = json!({"state":plan["state"],"override":request});
        let before = Some(plan["before"].clone()).filter(|v| !v.is_null());
        let changed = |revision: u64| Changed {
            before: before.clone(),
            after: Some(next.clone()),
            revision: Some(revision),
            ..Default::default()
        };
        let wrote = match plan["read"].as_u64() {
            Some(read) => {
                note_written(h, &plan["before"], read).await?;
                h.doc_update(&name, next.clone(), Revision(read)).await
            }
            None => h.doc_create(&name, next.clone()).await,
        };
        match wrote {
            Ok(revision) => return Ok(changed(revision.0)),
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
        // This request's own write, or another's.
        if let Some(d) = h.doc_get(&name).await?
            && d.value["override"] == request
        {
            return Ok(changed(d.revision.0));
        }
        // Who replaced a write of this request noted it first.
        let plan = h.doc_get(&plan_name).await?.context("no plan")?;
        if let Some(revision) = plan.value["revision"].as_u64() {
            return Ok(changed(revision));
        }
        bail!("the control record of {host} changed after it was read: look at it, and ask anew")
    }

    async fn plan(&self, h: &dyn Hub, way: &str, host: &str, old: Option<&Doc>) -> Result<Value> {
        let now = old.map_or("active", |d| {
            d.value["state"].as_str().unwrap_or("not readable")
        });
        let refused = if !self.is_builder(h, host, old.is_some()).await? {
            format!("{host} is no builder")
        } else if way == "retire" && now == "retired" {
            format!(
                "the builder of {host} is retired already: `hgl-ai build override resume {host} \
                 --reason TEXT` ends that"
            )
        } else if way == "resume" && !matches!(now, "draining" | "retired") {
            format!("the builder of {host} is neither drained nor retired: its state is {now}")
        } else {
            let state = if way == "retire" { "retired" } else { "active" };
            return Ok(json!({"host":host,"state":state,
                "read":old.map(|d| d.revision.0),"before":old.map(|d| &d.value)}));
        };
        Ok(json!({"host":host,"refused":refused}))
    }

    /// Whether `host` has a builder. With one hub identity for all builders no host file
    /// lists them, so one counts that has started or has a control record.
    async fn is_builder(&self, h: &dyn Hub, host: &str, controlled: bool) -> Result<bool> {
        let cfg = &self.lane.cfg;
        if host == cfg.host || cfg.peers.contains_key(host) {
            return Ok(true);
        }
        Ok(h.host().is_none()
            && (controlled || h.doc_get(&owner::owner_doc(host)).await?.is_some()))
    }
}
