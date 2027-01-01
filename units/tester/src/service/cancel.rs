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

/// It is not known yet whether this cancel is on the hub, so the kit gives the request again,
/// also after a restart. Neither yes nor no would be safe: the run can still pass.
#[derive(Debug, thiserror::Error)]
#[error("it is not known yet whether this run ends")]
pub(super) struct Later;

impl Worker {
    pub(super) async fn cancel_work(&self, h: &dyn Hub, m: &Message) -> Result<Reply> {
        ensure!(
            m.env.sender == "lander" && m.env.v == 1 && m.env.from_seat().is_none(),
            "only the lander can cancel work"
        );
        let id = field(&m.body, "id")?;
        let beside = self.is_beside(id);
        match self.cancel_run(h, id, field(&m.body, "reason")?).await {
            Ok(()) => Ok(Reply::accepted()),
            Err(e) if beside && !e.is::<Refusal>() && self.may_stand(id, &e) => {
                tracing::warn!(%id, %e, "{Later}");
                Err(Later.into())
            }
            Err(e) => Err(e),
        }
    }

    async fn cancel_run(&self, h: &dyn Hub, id: &str, why: &str) -> Result<()> {
        let Some(d) = h.doc_get(&key(id)).await?.filter(|d| pending(&d.value)) else {
            return Ok(());
        };
        if !self.owns(&d.value) {
            return Err(Refusal("wrong tester".into()).into());
        }
        if reason(h, &d.value).await?.as_deref() != Some(why) {
            return Err(Refusal("no matching cancellation".into()).into());
        }
        // An earlier tester that still runs it ends it, and reads the saved reason then.
        if self.is_beside(id) {
            self.cancel_beside(h, &d.value).await?;
            // One that was let go meanwhile can have begun here without the mark.
            if self.is_beside(id) {
                return Ok(());
            }
        }
        // The job may already have committed its own result. Either outcome stands.
        self.end(h, id).await.map(drop)
    }
}
