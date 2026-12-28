//! The lander saves the reason before interrupting the owner. Read it again
//! at admission and settlement, including after a restart or a lost reply.
use super::*;

pub(super) async fn reason(h: &dyn Hub, r: &Value) -> Result<Option<String>> {
    if r["ready_placement"].is_string() {
        let original = field(&r["asked"]["request"]["body"], "id")?;
        if let Some(reason) = for_id(h, original).await? {
            return Ok(Some(reason));
        }
        if r["id"] == original {
            return Ok(None);
        }
        return for_id(h, field(r, "id")?).await;
    }
    if !matches!(r["purpose"].as_str(), Some("gate" | "ready"))
        || !r["replaces"].is_null()
        || !r["retry_of"].is_null()
        || (r["asked"]["request"]["body"]["id"] != r["id"] && r["automatic_retry"] != true)
        || r["asked"]["request"]["env"]["sender"] == "operator"
    {
        return Ok(None);
    }
    let id = field(r, "id")?;
    for_id(h, id).await
}

async fn for_id(h: &dyn Hub, id: &str) -> Result<Option<String>> {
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
            ensure!(d.value["host"] == self.lane.cfg.host, "wrong builder");
            ensure!(
                reason(h, &d.value).await?.as_deref() == Some(field(&m.body, "reason")?),
                "no matching cancellation"
            );
            // The job may already have committed its own result. Either outcome stands.
            self.stop(h, id).await?;
        }
        Ok(Reply::accepted())
    }
}
