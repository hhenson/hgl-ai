//! Ways past a state of a builder that no build of its own ends (hgl-ai#4390): a former
//! command that is not proven gone, and a builder that is drained or retired. The kit may
//! give one request twice, so each way finds its own write by the request's id.
use super::*;

/// Which request set aside the missing proof of the record `nonce`.
fn settled_doc(nonce: &str) -> String {
    format!("doc.builder.settled.{nonce}")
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

    async fn write_control(
        &self,
        h: &dyn Hub,
        request: &str,
        way: &str,
        host: &str,
    ) -> Result<Changed> {
        let name = format!("doc.builder.control.{host}");
        let old = h.doc_get(&name).await?;
        let state = if way == "retire" { "retired" } else { "active" };
        let changed = |after: &Value, revision: u64| Changed {
            before: after.get("was").cloned(),
            after: Some(after.clone()),
            revision: Some(revision),
            ..Default::default()
        };
        if let Some(d) = &old
            && d.value["override"] == request
            && d.value["state"] == state
        {
            return Ok(changed(&d.value, d.revision.0));
        }
        ensure!(
            self.is_builder(h, host, old.is_some()).await?,
            "{host} is no builder"
        );
        let now = old.as_ref().map_or("active", |d| {
            d.value["state"].as_str().unwrap_or("not readable")
        });
        if way == "retire" {
            ensure!(
                now != "retired",
                "the builder of {host} is retired already: `hgl-ai build override resume {host} \
                 --reason TEXT` ends that"
            );
        } else {
            ensure!(
                matches!(now, "draining" | "retired"),
                "the builder of {host} is neither drained nor retired: its state is {now}"
            );
        }
        let mut next = json!({"state":state,"override":request});
        if let Some(d) = &old {
            let mut was = d.value.clone();
            if let Some(fields) = was.as_object_mut() {
                fields.remove("was");
            }
            next["was"] = was;
        }
        let wrote = match &old {
            Some(d) => h.doc_update(&name, next.clone(), d.revision).await,
            None => h.doc_create(&name, next.clone()).await,
        };
        match wrote {
            Ok(revision) => Ok(changed(&next, revision.0)),
            Err(HubError::Conflict { .. }) => bail!(
                "the control record of {host} changed after it was read: look at it, and ask anew"
            ),
            Err(e) => Err(e.into()),
        }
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
