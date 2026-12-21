//! Only the read phase can be cancelled at expiry. After a binding may
//! have committed, resolve the write and finish the saved submission.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};

const RUN: &str = "doc.tester.request.";
const AGAIN: &str = "doc.tester.again.";

async fn before_deadline<T>(
    h: &dyn Hub,
    m: &Message,
    read: impl Future<Output = Result<T>>,
) -> Result<T> {
    let Some(end) = m.env.until else {
        return read.await;
    };
    let clock = h.clock();
    tokio::select! {
        biased;
        _ = clock.until(end) => bail!("late: request expired"),
        result = read => {
            ensure!(clock.now() < end, "late: request expired");
            result
        }
    }
}

impl Worker {
    pub(super) async fn request(&self, h: &dyn Hub, m: &Message) -> Result<Reply> {
        if m.env.kind == "req.tester.log" {
            return before_deadline(
                h,
                m,
                retry_unreachable(h, &m.env.id, || self.log_reply(h, m)),
            )
            .await;
        }
        let plan = before_deadline(
            h,
            m,
            retry_unreachable(h, &m.env.id, || self.plan_request(h, m)),
        )
        .await?;
        let id = Self::check_submission(&plan)?;
        let run = retry_until(h, &m.env.id, m.env.until, || bind(h, m, id, &plan)).await?;
        self.submit_bound(h, run).await
    }

    async fn log_reply(&self, h: &dyn Hub, m: &Message) -> Result<Reply> {
        let d = get(h, field(&m.body, "id")?).await?;
        let leader = get(h, work(&d.value)).await?.value;
        ensure!(leader["host"] == self.lane.cfg.host, "wrong log host");
        if leader["gone"] == true {
            return Ok(Reply::value(
                json!({"gone":"with-task","task":task(&leader)}),
            ));
        }
        let bytes = self.lane.log(field(&leader, "id")?, &m.body)?;
        Ok(Reply::value(json!({"data":STANDARD.encode(bytes)})))
    }

    async fn plan_request(&self, h: &dyn Hub, m: &Message) -> Result<Value> {
        let run = match m.env.kind.as_str() {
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
            _ => bail!("unknown request"),
        };
        // A refused collision must not leave work for startup to resurrect.
        ensure!(
            !self.intake.lock().await.contains(field(&run, "id")?),
            "replacement id reserved"
        );
        Ok(run)
    }

    async fn submit_bound(&self, h: &dyn Hub, run: Value) -> Result<Reply> {
        let id = field(&run, "id")?;
        retry_unreachable(h, id, || self.submit(h, run.clone())).await
    }

    // The kit refuses expired redeliveries before they reach this worker.
    // Restore the queue before start's normal scan dispatches queued runs.
    pub(super) async fn restore_requests(&self, h: &dyn Hub, rows: &[Value]) -> Result<()> {
        let mut known: BTreeSet<_> = rows
            .iter()
            .filter_map(|r| r["id"].as_str().map(str::to_owned))
            .collect();
        for prefix in [RUN, AGAIN] {
            for name in h.doc_keys(prefix).await? {
                let Some(mut doc) = h.doc_get(&name).await? else {
                    continue;
                };
                let run = doc.value["submission"].take();
                // Older bindings contain the ID and ask only.
                if run["host"] != self.lane.cfg.host {
                    continue;
                }
                let id = Self::check_submission(&run)?;
                ensure!(doc.value["id"] == id, "binding names another run");
                if known.insert(id.to_owned()) && !self.intake.lock().await.contains(id) {
                    self.submit_bound(h, run).await?;
                }
            }
        }
        Ok(())
    }
}

// A renewed delivery can change its clock, deadline and inbox. A run
// already contains its request. Only again needs a separate copy of the ask.
async fn bind(h: &dyn Hub, m: &Message, proposed: &str, plan: &Value) -> Result<Value> {
    let again = m.env.kind == "req.tester.again";
    let prefix = if again { AGAIN } else { RUN };
    let name = format!("{prefix}{}", m.env.id);
    let ask = json!({"env":m.env.fixed(),"body":m.body});
    let mut binding = json!({"id":proposed,"submission":plan});
    if again {
        binding["ask"] = ask.clone();
    }
    ensure!(
        serde_json::to_vec(&binding)?.len() <= hgl_ai_kit::hub::nats::MAX_DOC_BYTES,
        "binding exceeds hub document limit"
    );
    ensure!(
        m.env.until.is_none_or(|t| h.clock().now() < t),
        "late: request expired"
    );
    let mut first = match h.doc_create(&name, binding).await {
        Ok(_) => return Ok(plan.clone()),
        Err(e @ (HubError::Conflict { .. } | HubError::Unreachable { .. })) => {
            let read = retry_unreachable(h, &m.env.id, || async { Ok(h.doc_get(&name).await?) });
            // A definite conflict wrote nothing. Only a lost acknowledgement
            // requires us to resolve the write even after the deadline.
            if matches!(e, HubError::Conflict { .. }) {
                before_deadline(h, m, read).await?
            } else {
                read.await?
            }
            .ok_or(e)?
            .value
        }
        Err(e) => return Err(e.into()),
    };
    let id = field(&first, "id")?.to_owned();
    let mut run = first["submission"].take();
    let saved = if first["ask"].is_object() {
        first["ask"].take()
    } else {
        let original = &run["asked"]["request"];
        let env: hgl_ai_kit::Envelope = serde_json::from_value(original["env"].clone())?;
        json!({"env":env.fixed(), "body":original["body"]})
    };
    if again {
        ensure!(saved == ask, "request id names another retry");
    } else {
        ensure!(
            saved == ask && id == proposed,
            "request id names another run"
        );
    }
    if run.is_null() {
        // Bindings from before startup recovery only froze the winning ID.
        run = plan.clone();
        run["id"] = id.clone().into();
    }
    ensure!(run["id"] == id, "binding names another run");
    Ok(run)
}
