//! Retry reads up to the request deadline. Once the request owns a run
//! ID, finish that submission even if the caller has stopped waiting.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};

impl Worker {
    pub(super) async fn request(&self, h: &dyn Hub, m: &Message) -> Result<Reply> {
        retry_until(h, &m.env.id, m.env.until, || self.request_once(h, m)).await
    }

    async fn request_once(&self, h: &dyn Hub, m: &Message) -> Result<Reply> {
        let mut run = match m.env.kind.as_str() {
            "req.tester.run" => plan::request(h, &self.lane.cfg.host, m).await?,
            "req.tester.again" => {
                let old = get(h, field(&m.body, "id")?).await?.value;
                let leader = get(h, work(&old)).await?;
                ensure!(
                    !pending(&old) && (!judged(&old) || leader.value["replaced"].is_object()),
                    "run is still in force"
                );
                let mut r = plan::repeat(h, &next_id(m, "again"), &old);
                r["retry_of"] = old["id"].clone();
                r["retry_request"] = m.env.id.clone().into();
                r
            }
            "req.tester.log" => {
                let d = get(h, field(&m.body, "id")?).await?;
                let leader = get(h, work(&d.value)).await?.value;
                ensure!(leader["host"] == self.lane.cfg.host, "wrong log host");
                if leader["gone"] == true {
                    return Ok(Reply::value(
                        json!({"gone":"with-task","task":task(&leader)}),
                    ));
                }
                let bytes = self.lane.log(field(&leader, "id")?, &m.body)?;
                return Ok(Reply::value(json!({"data":STANDARD.encode(bytes)})));
            }
            _ => bail!("unknown request"),
        };
        let proposed = Self::check_submission(&run)?;
        let id = bind(h, m, proposed).await?;
        run["id"] = id.clone().into();
        retry_unreachable(h, &id, || self.submit(h, run.clone())).await
    }
}

// A renewed delivery can change its clock, deadline and inbox. Keep the
// existing again bindings and also pin caller-chosen IDs for run requests.
async fn bind(h: &dyn Hub, m: &Message, proposed: &str) -> Result<String> {
    let again = m.env.kind == "req.tester.again";
    let prefix = if again { "again" } else { "request" };
    let name = format!("doc.tester.{prefix}.{}", m.env.id);
    let ask = json!({"env":m.env.fixed(),"body":m.body});
    ensure!(
        m.env.until.is_none_or(|t| h.clock().now() < t),
        "late: request expired"
    );
    match h.doc_create(&name, json!({"id":proposed,"ask":ask})).await {
        Ok(_) => Ok(proposed.into()),
        Err(e @ (HubError::Conflict { .. } | HubError::Unreachable { .. })) => {
            // Do not abandon an uncertain first write at expiry. Only a
            // confirmed absence permits another attempt under the deadline.
            let first = retry_unreachable(h, &m.env.id, || async { Ok(h.doc_get(&name).await?) })
                .await?
                .ok_or(e)?;
            if first.value["ask"] != ask {
                bail!(if again {
                    "request id names another retry"
                } else {
                    "request id names another run"
                });
            }
            let id = field(&first.value, "id")?;
            ensure!(again || id == proposed, "request names another run");
            Ok(id.to_owned())
        }
        Err(e) => Err(e.into()),
    }
}
