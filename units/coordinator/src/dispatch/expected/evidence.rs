//! Read completions for the exact tick. A plan, a start or a request from
//! another source cannot stand in for a successful result.
use super::*;
use crate::schema::accepts;

impl Job {
    pub(super) async fn pass(&self, hub: &dyn Hub, tick: &Value) -> Result<Value> {
        let repo = token(&self.repo)?;
        match self.source.as_str() {
            "triage" => {
                let last = read(hub, &daily(&self.repo)?).await?;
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
            "nightly" => return self.nightly(hub, tick).await,
            "integration" => {
                let mut newest = Value::Null;
                let prefix = format!("doc.integration.run.{repo}.");
                for key in hub.doc_keys(&prefix).await? {
                    let run = read(hub, &key).await?;
                    if run["repo"] != self.repo
                        || run["asked_by"] != "tick"
                        || stamp(&run["started_at"]) < stamp(&tick["at"])
                        || stamp(&run["started_at"]) <= stamp(&newest["started_at"])
                    {
                        continue;
                    }
                    ensure!(
                        accepts("doc.integration.run.v1", &run)
                            && key.strip_prefix(&prefix) == run["commit"].as_str(),
                        "invalid integration result"
                    );
                    newest = json!({"started_at":run["started_at"]});
                    if run["state"] == "ended" {
                        newest["ended_at"] = run["ended_at"].clone();
                        newest["result"] = run["result"].clone();
                        newest["count"] = json!(1);
                    }
                }
                return Ok(newest);
            }
            "daily" => {
                let unit = self.unit.as_deref().context("missing daily unit")?;
                let key = format!("doc.{unit}.pass.{}.{repo}", token(&self.schedule)?);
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

    async fn nightly(&self, hub: &dyn Hub, tick: &Value) -> Result<Value> {
        let id = tick["id"].as_str().context("missing tick id")?;
        let prefix = format!("doc.tester.nightly.{id}");
        let mut plans = hub.doc_keys(&format!("{prefix}.")).await?;
        if hub.doc_get(&prefix).await?.is_some() {
            plans.push(prefix);
        }
        if plans.is_empty() {
            return Ok(Value::Null);
        }
        let started = json!({"started_at":tick["at"]});
        let mut ended = stamp(&tick["at"]).context("missing tick time")?;
        let mut ids = BTreeSet::new();
        let mut failed = false;
        for key in plans {
            let plan = read(hub, &key).await?;
            ensure!(
                accepts("doc.tester.nightly.v1", &plan) && plan["tick"] == tick["tick"],
                "invalid nightly plan"
            );
            if plan.get("state").is_some_and(|s| s != "queued") {
                return Ok(started);
            }
            let Some(runs) = plan["runs"].as_array() else {
                return Ok(started);
            };
            for selected in runs {
                let Some(repo) = selected["repo"].as_str() else {
                    return Ok(started);
                };
                if repo != self.repo {
                    continue;
                }
                let Some(run_id) = selected["id"]
                    .as_str()
                    .filter(|s| hgl_ai_kit::hub::is_id(s))
                else {
                    return Ok(started);
                };
                if !ids.insert(run_id.to_owned()) {
                    return Ok(started);
                }
                let run = read(hub, &format!("doc.tester.run.{run_id}")).await?;
                let asked = &run["asked"]["event"];
                if !accepts("doc.tester.run.v2", &run)
                    || run["id"] != run_id
                    || run["repo"] != repo
                    || run["purpose"] != "nightly"
                    || asked["purpose"] != "nightly"
                    || asked["unit"] != run["unit"]
                    || asked["build"] != run["build"]
                    || stamp(&run["started_at"]) < stamp(&tick["at"])
                    || asked["kind"] != "evt.scheduler.tick"
                    || asked["id"] != id
                    || !run["replaced"].is_null()
                {
                    return Ok(started);
                }
                match run["status"].as_str() {
                    Some("pass") => (),
                    Some("fail" | "not_run") => failed = true,
                    _ => return Ok(started),
                }
                let Some(at) = stamp(&run["ended_at"]) else {
                    return Ok(started);
                };
                if Some(at) < stamp(&run["started_at"]) {
                    return Ok(started);
                }
                ended = ended.max(at);
            }
        }
        Ok(json!({"started_at":tick["at"],"ended_at":utc_stamp(ended),
            "count":ids.len(),"result":if failed {"failed"} else {"passed"}}))
    }
}
