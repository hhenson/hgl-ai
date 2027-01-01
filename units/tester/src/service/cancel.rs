//! The lander saves the reason before interrupting the owner. Read it again
//! at admission and settlement, including after a restart or a lost reply.
use super::*;

pub(super) async fn reason(h: &dyn Hub, r: &Value) -> Result<Option<String>> {
    if !matches!(r["purpose"].as_str(), Some("gate" | "ready"))
        || !r["replaces"].is_null()
        || (!r["retry_of"].is_null() && r["automatic_retry"] != true)
        || r["asked"]["event"]["kind"] != "evt.builder.built"
        || r["asked"]["event"]["build"] != r["build"]
        || !r["asked"]["request"].is_null()
    {
        return Ok(None);
    }
    let id = field(r, "build")?;
    let Some(d) = h.doc_get(&format!("doc.lander.cancel.{id}")).await? else {
        return Ok(None);
    };
    let mut contracts = Contracts::built().map_err(anyhow::Error::msg)?;
    ensure!(
        d.value["id"] == id
            && contracts
                .check_value("doc.lander.cancel.v1", &d.value)
                .is_empty(),
        "invalid cancellation"
    );
    Ok(Some(field(&d.value, "reason")?.to_owned()))
}

impl Worker {
    pub(super) async fn cancel_work(&self, h: &dyn Hub, m: &Message) -> Result<Reply> {
        ensure!(
            m.env.sender == "lander" && m.env.v == 1 && m.env.from_seat().is_none(),
            "only the lander can cancel work"
        );
        let id = field(&m.body, "id")?;
        if let Some(d) = h.doc_get(&key(id)).await?
            && pending(&d.value)
        {
            ensure!(self.owns(&d.value), "wrong tester");
            ensure!(
                reason(h, &d.value).await?.as_deref() == Some(field(&m.body, "reason")?),
                "no matching cancellation"
            );
            let beside = self.is_beside(id);
            match self.cancel_run(h, &d.value).await {
                // The lander asks once, and the next request does not wait for this one.
                Err(e) if beside && self.may_stand(id, &e) => {
                    tracing::warn!(%id, %e, "this cancel is tried again");
                    self.cancel_later(id.into());
                }
                known => known?,
            }
        }
        Ok(Reply::accepted())
    }

    async fn cancel_run(&self, h: &dyn Hub, r: &Value) -> Result<()> {
        let id = field(r, "id")?;
        // An earlier tester that still runs it ends it, and reads the saved reason then.
        if self.is_beside(id) {
            self.cancel_beside(h, r).await?;
            // One that was let go meanwhile can have begun here without the mark.
            if self.is_beside(id) {
                return Ok(());
            }
        }
        // The job may already have committed its own result. Either outcome stands.
        self.end(h, id).await.map(drop)
    }

    /// End the run `id`, which an earlier tester has, if the lander has saved a reason for it.
    /// This goes on until it is done or the run is over. The next start takes it up again
    /// where this tester ends before.
    pub(super) fn cancel_later(&self, id: String) {
        let Some(h) = self.serving.lock().unwrap().clone() else {
            return;
        };
        let worker = self.clone();
        let mut stop = self.stop.subscribe();
        let clock = h.clock();
        let start = clock.now();
        self.retries.lock().unwrap().spawn(async move {
            let stopped = async {
                let _ = stop.wait_for(|s| *s).await;
            };
            let attempt = || async {
                let h = h.as_ref();
                let r = get(h, &id).await?.value;
                if pending(&r) && worker.owns(&r) && reason(h, &r).await?.is_some() {
                    worker.cancel_run(h, &r).await?;
                }
                anyhow::Ok(Some(()))
            };
            if let Err(e) = attempt().await {
                tracing::warn!(%id, %e, "looking again for a cancel");
                retry_on_clock(clock, start, &id, stopped, attempt).await;
            }
        });
    }
}
