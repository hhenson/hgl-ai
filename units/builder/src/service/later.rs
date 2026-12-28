//! A retry of a placed Ready that the coordinator asked for. It serves no request while it
//! waits for the answer, and only it chooses a host. So the retry is accepted as a document,
//! and the builders place it once the answer is out, also after a restart.
use super::routing::ready::For;
use super::*;

pub(super) const PLACES: &str = "doc.builder.ready-again.";

fn accepted(id: &str) -> Reply {
    Reply {
        value: Some(json!({"id":id})),
        ..Reply::accepted()
    }
}

impl Worker {
    /// Whether the answer to the retry `m` of `old` has to come before its placement.
    async fn answers_first(&self, h: &dyn Hub, m: &Message, old: &Value) -> Result<bool> {
        Ok(m.env.sender == "coordinator"
            && h.host().is_some()
            && self.placed_anew(h, old).await?
            && self.place_ready(h, m, &old["asked"]["request"]).await?)
    }

    /// Accept the retry `m` of `old` and leave its placement to [`Self::place_accepted`].
    /// `None`: it is placed before the answer, as any other.
    pub(super) async fn place_later(
        &self,
        h: &dyn Hub,
        m: &Message,
        old: &Value,
    ) -> Result<Option<Reply>> {
        let id = next_id(m, "again");
        let name = format!("{PLACES}{id}");
        // Taken by an earlier delivery, whatever the switch says by now.
        if h.doc_get(&name).await?.is_some() {
            return Ok(Some(accepted(&id)));
        }
        if !self.answers_first(h, m, old).await? {
            return Ok(None);
        }
        if let Some(d) = h.doc_get(&key(&id)).await? {
            ensure!(d.value["again_of"] == old["id"], IdTaken);
            return Ok(Some(accepted(&id)));
        }
        if let Some(reason) = cancel::reason(h, old).await? {
            bail!(reason);
        }
        ensure!(!self.task_over(h, old).await?, absent::TASK_OVER);
        // Known at once, so that the coordinator can tell of it.
        ensure!(
            self.has_pair(h, asked_body(&old["asked"])).await?,
            routing::NO_PAIR
        );
        let place = json!({"build":old["id"],"request":m.to_json()});
        match h.doc_create(&name, place).await {
            Ok(_) | Err(HubError::Conflict { .. }) => Ok(Some(accepted(&id))),
            Err(e) => Err(e.into()),
        }
    }

    /// Place the accepted retry of the document `name`. Every builder tries, and the one that
    /// the coordinator chooses makes the build. True once nothing is left to do.
    pub(super) async fn place_accepted(&self, h: &Bus, name: &str) -> Result<bool> {
        let hub = h.as_ref();
        let Some(place) = hub.doc_get(name).await? else {
            return Ok(true);
        };
        let id = name.strip_prefix(PLACES).context("no accepted retry")?;
        let old = get(hub, field(&place.value, "build")?).await?.value;
        if let Some(made) = hub.doc_get(&key(id)).await? {
            // Only its own builder can start it. Until then this note stays for that.
            if made.value["status"] == "queued" {
                if made.value["host"] != self.lane.cfg.host || !self.takes_over(hub).await? {
                    return Ok(false);
                }
                self.start_queued(h.clone(), id).await?;
            }
        } else if !self.retried(hub, &old).await? {
            if !self.takes_over(hub).await? {
                return Ok(false);
            }
            let m = Message::decode(
                &serde_json::to_vec(&place.value["request"])?,
                hgl_ai_kit::Place::new("REQ", 1),
            )
            .map_err(anyhow::Error::msg)?;
            let request = &old["asked"]["request"];
            let choice = self
                .choose_ready(hub, request, &Value::Null, For::Recovery, None)
                .await?;
            if choice["host"] != self.lane.cfg.host {
                return Ok(false);
            }
            if self.retried(hub, &old).await? {
                return Ok(false);
            }
            self.again_as(h.clone(), &m, &old, "again", id.to_owned(), Some(&choice))
                .await?;
        }
        // The record of the build says the rest.
        match hub.doc_delete(name, place.revision).await {
            Ok(()) | Err(HubError::Conflict { .. }) => Ok(true),
            Err(e) => Err(e.into()),
        }
    }

    /// Whether nobody waits for a retry of `old` any more: its task or its change is over, or
    /// another build has taken up the same ask since.
    async fn retried(&self, h: &dyn Hub, old: &Value) -> Result<bool> {
        if self.task_over(h, old).await? || cancel::reason(h, old).await?.is_some() {
            return Ok(true);
        }
        Ok(self.built_since(h, old).await?
            || (self.history(h).await?.values()).any(|d| d.value["again_of"] == old["id"]))
    }
}
