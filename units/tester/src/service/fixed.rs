//! The one run of a fixed main. The builder reserved its id in the passing build before it
//! published the event, so the create of that record is the claim, for each publication of
//! the event and on each host.
use super::*;

impl Worker {
    pub(super) async fn take_main(&self, h: &dyn Hub, m: &Message) -> Result<()> {
        let b = &m.body;
        if !self.claims(h, b) {
            return Ok(());
        }
        let r = plan::fixed::run(h, &self.lane.cfg.host, m).map_err(refusal)?;
        let (id, _) = Self::check_submission(&r).map_err(refusal)?;
        self.check_handoff(h, &r).await?;
        if h.host().is_some()
            && let Some(saved) = self.existing_or_peer_claim(h, &key(id), b).await?
            && !self.owns(&saved.value)
        {
            return Self::check_replay(&saved.value, &r).map_err(refusal);
        }
        match self.queue_checked(h, &r, id, true).await {
            Ok(_) => Ok(()),
            Err(e) if e.is::<HubError>() => Err(e),
            // Another run has the reserved id. No later try would change that.
            Err(e) => Err(refusal(e)),
        }
    }

    /// A saved verdict that contradicts its handoff is not published as one.
    pub(super) async fn recover_main(&self, h: &dyn Hub, r: &Value) -> Result<()> {
        if !plan::fixed::is(r) || !judged(r) || r["published"] == true || r["sent_verdict"] == true
        {
            return Ok(());
        }
        let Err(why) = plan::fixed::check_run(r) else {
            return Ok(());
        };
        amend(h, field(r, "id")?, |now| {
            let own = self.current(now) && judged(now);
            let owed = own && now["published"] != true && now["sent_verdict"] != true;
            if owed {
                not_run(now, &why.to_string(), None);
            }
            Ok(owed)
        })
        .await
        .map(drop)
    }

    /// The event alone starts nothing: the builder's record has to hand over this run.
    async fn check_handoff(&self, h: &dyn Hub, r: &Value) -> Result<()> {
        let name = format!("{}{}", lane::BUILDS, field(r, "build")?);
        let doc = h.doc_get(&name).await?;
        let doc = doc.context("unknown build").map_err(refusal)?;
        self.lane
            .check_build(&name, &doc.value)
            .and_then(|()| crate::asker::check_build(r, &doc.value))
            .map_err(refusal)
    }
}
