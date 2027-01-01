//! The lander saves the reason before interrupting the owner. Read it again
//! at admission and settlement, including after a restart or a lost reply.
use super::*;

pub(super) async fn reason(h: &dyn Hub, r: &Value) -> Result<Option<String>> {
    if r["ready_placement"].is_string() || r["placing"].is_object() {
        return of_chain(h, r).await;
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

/// The stop of a placed Ready, or of a build that it carries on by itself. The lander marks the
/// build that it finds in force, which can be a pass that its fence replaces later. An
/// operator's own retry is a new start: a stop from before it does not end it.
async fn of_chain(h: &dyn Hub, r: &Value) -> Result<Option<String>> {
    let original = field(&r["asked"]["request"]["body"], "id")?;
    let mut seen = BTreeSet::new();
    let mut r = r.clone();
    loop {
        let id = field(&r, "id")?.to_owned();
        if let Some(reason) = for_id(h, &id).await? {
            return Ok(Some(reason));
        }
        if id == original || !seen.insert(id.clone()) {
            return Ok(None);
        }
        // The fenced pass first: the build that replaces it has no other mark of its start.
        if let Some(old) = r["replaces"].as_str()
            && let Some(fenced) = h.doc_get(&key(old)).await?
            && fenced.value["replaced"]["ready_run"].is_string()
            && fenced.value["replaced"]["by"] == *id
        {
            r = fenced.value;
            continue;
        }
        if r["automatic_retry"] != true {
            return Ok(None);
        }
        // A retry from before the link names only the first build.
        let before = r["again_of"].as_str().unwrap_or(original).to_owned();
        match h.doc_get(&key(&before)).await? {
            Some(d) => r = d.value,
            None => return for_id(h, &before).await,
        }
    }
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
