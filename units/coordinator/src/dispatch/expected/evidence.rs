//! Read completions for the exact tick. A start or a request from
//! another source cannot stand in for a successful result.
use super::*;
use crate::schema::accepts;

impl Job {
    pub(super) async fn pass(&self, hub: &dyn Hub, tick: &Value) -> Result<Value> {
        let repo = token(&self.repo)?;
        match self.source.as_str() {
            "triage" => {
                let place = tick["place"].as_u64().context("missing tick place")?;
                let last = read(hub, &daily(&self.repo, place)?).await?;
                if last["place"] == tick["place"] {
                    return Ok(last);
                }
                let doc = read(hub, &format!("doc.coordinator.triage.{repo}")).await?;
                let pass = &doc["pass"];
                if doc["repo"] == self.repo
                    && pass["cause"] == "daily"
                    && pass["place"] == tick["place"]
                {
                    return Ok(json!({"started_at":pass["at"]}));
                }
            }
            "daily" => {
                let unit = self.unit.as_deref().context("missing daily unit")?;
                let id = tick["id"].as_str().context("missing tick id")?;
                let key = format!("doc.{unit}.pass.{}.{repo}.{id}", token(&self.schedule)?);
                let pass = read(hub, &key).await?;
                if pass["repo"] == self.repo && pass["tick"] == tick["id"] {
                    ensure!(accepts("work-pass.v1", &pass), "invalid daily result");
                    let end = &pass["ended"];
                    return Ok(json!({"started_at":pass["started_at"],"ended_at":end["at"],
                        "result":end["result"],"count":end["count"]}));
                }
            }
            _ => bail!("unknown job source"),
        }
        Ok(Value::Null)
    }
}
