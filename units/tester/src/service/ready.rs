//! One live run for each placed Ready. The retries of one ask and build have a record
//! each, whose revisions order nothing between them. So `doc.tester.ready.*` names the
//! one run that may start, state a result or be fenced for a rebuild. It passes to
//! another run only once that one has ended, with no fence and no result in force, or is
//! over with its task. That one neither starts nor is fenced, whenever it settles. An end
//! is final. So while a run is pending and named, its own revision alone decides between
//! its result and its fence.
use super::*;

const FENCED: &str = "Ready fenced for rebuild";

/// The document of the ask and the build of `r`. One that borrows the pack has another.
pub(super) fn slot(r: &Value) -> String {
    let of = json!([r["asked"]["event"]["ask"], r["build"]]).to_string();
    let hash = crate::lane::digest(of.as_bytes());
    format!("doc.tester.ready.{hash:016x}")
}

/// Why the run `id` keeps the others of its Ready out.
async fn keeps(h: &dyn Hub, id: &str) -> Result<Option<String>> {
    let mut doc = h.doc_get(&key(id)).await?;
    while let Some(d) = doc {
        let r = &d.value;
        if r["ready_rebuild"] == true {
            return Ok(Some(FENCED.into()));
        }
        if !pending(r) {
            // `fresh` replaces the run whose result this one states.
            let stands = judged(r)
                && r["replaced"].is_null()
                && get(h, work(r)).await?.value["replaced"].is_null();
            return Ok(stands.then(|| format!("run {id} of this Ready has a result{}", past(r))));
        }
        if r["closed"] == true {
            return Ok(None);
        }
        if !closing::ended(h, r).await? {
            return Ok(Some(format!(
                "run {id} of this Ready is not over{}",
                past(r)
            )));
        }
        // Its fence or result can have come before the closure and after the read above.
        // None can come after the closure, so the same revision now is the last word.
        doc = h.doc_get(&key(id)).await?;
        if doc.as_ref().is_some_and(|now| now.revision == d.revision) {
            return Ok(None);
        }
    }
    Ok(None)
}

impl Worker {
    /// Name `r` as the live run of its placed Ready. The answer says why it cannot be.
    /// Asked again, it changes nothing.
    pub(super) async fn claim_ready(&self, h: &dyn Hub, r: &Value) -> Result<Option<String>> {
        let (name, id) = (slot(r), field(r, "id")?);
        loop {
            let run = json!({"run":id});
            let written = match h.doc_get(&name).await? {
                None => h.doc_create(&name, run).await,
                Some(d) if d.value["run"] == id => return Ok(None),
                Some(d) => {
                    if let Some(why) = keeps(h, field(&d.value, "run")?).await? {
                        return Ok(Some(why));
                    }
                    h.doc_update(&name, run, d.revision).await
                }
            };
            match written {
                Ok(_) => return Ok(None),
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Why no further run of the Ready of `r` can start now. It writes nothing.
    pub(super) async fn ready_taken(&self, h: &dyn Hub, r: &Value) -> Result<Option<String>> {
        if !plan::ready_release(r) {
            return Ok(None);
        }
        match h.doc_get(&slot(r)).await? {
            Some(d) => keeps(h, field(&d.value, "run")?).await,
            None => Ok(None),
        }
    }

    /// Whether a run of the ask and build of `r` calls for a rebuild.
    pub(super) async fn fenced(&self, h: &dyn Hub, r: &Value) -> Result<bool> {
        Ok(self.ready_taken(h, r).await?.as_deref() == Some(FENCED))
    }

    /// Date the run `r` that a request makes, if it is a placed Ready.
    pub(super) async fn date_ready(&self, h: &dyn Hub, r: &mut Value) -> Result<()> {
        if self.placement(h, r).await?.is_some() {
            closing::date(h, r).await?;
        }
        Ok(())
    }

    /// Check before forwarding and again on receipt. Only the receiver
    /// needs to be the host of the placed build.
    pub(super) async fn repeat_build(&self, h: &dyn Hub, r: &Value) -> Result<Option<Value>> {
        kept::allow_repeat(h, r).await?;
        ensure!(r["ready_rebuild"] != true, FENCED);
        let build = self.placed_build(h, r).await?;
        if let Some(build) = &build {
            ensure!(!self.fenced(h, r).await?, FENCED);
            self.lane.in_force(h, build, None).await?;
        }
        Ok(build)
    }

    pub(super) async fn check_repeat(&self, h: &dyn Hub, r: &Value) -> Result<()> {
        if let Some(build) = self.repeat_build(h, r).await? {
            self.lane.check_placement(r, &build)?;
        }
        Ok(())
    }
}
