//! Only the read phase can be cancelled at expiry. After a binding may
//! have committed, resolve the write and finish the saved submission.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use std::collections::BTreeMap;

const RUN: &str = "doc.tester.request.";
const AGAIN: &str = "doc.tester.again.";

// The binding key and its precondition must be discoverable even if the
// writer dies before an in-flight create (or renewal update) lands.
fn binding_keys(names: Vec<String>, host: &str) -> BTreeMap<String, Option<Revision>> {
    let mut keys = BTreeMap::new();
    for name in names {
        if let Some((binding, suffix)) = name.rsplit_once(".intent.") {
            if let Some((revision, owner)) = suffix.split_once('.')
                && owner == host
                && let Ok(rev) = revision.parse()
            {
                let entry = keys.entry(binding.to_owned()).or_insert(None);
                *entry = (*entry).max(Some(Revision(rev)));
            }
        } else {
            keys.entry(name).or_insert(None);
        }
    }
    keys
}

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
        let run = bind(h, m, id, &plan).await?;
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
    // Each binding gets one attempt here. A missing reply must not hold
    // up dispatch or prevent the kit service from starting.
    pub(super) async fn restore_requests(&self, h: &Bus, rows: Vec<Value>) {
        let known = Arc::new(
            rows.into_iter()
                .filter_map(|r| r["id"].as_str().map(str::to_owned))
                .collect(),
        );
        let discover = async |prefix: &str| {
            if let Err(e) = self.restore_prefix(h, prefix, &known).await {
                tracing::warn!(%prefix, %e, "request list needs recovery");
                self.retry(
                    h.clone(),
                    prefix.into(),
                    Recovery::BindingList(known.clone()),
                );
            }
        };
        tokio::join!(discover(RUN), discover(AGAIN));
    }

    pub(super) async fn restore_prefix(
        &self,
        h: &Bus,
        prefix: &str,
        known: &Arc<BTreeSet<String>>,
    ) -> Result<()> {
        let mut stop = self.stop.subscribe();
        let names = tokio::select! {
            biased;
            _ = stop.wait_for(|s| *s) => return Ok(()),
            result = h.doc_keys(prefix) => match result {
                Ok(names) => names,
                Err(e) => return binding_error(prefix, e.into()),
            },
        };
        // Bound outstanding hub calls independently of test execution
        // slots. One slow binding cannot monopolize the scan.
        futures::stream::iter(binding_keys(names, &self.lane.cfg.host))
            .take_until(async {
                let _ = stop.wait_for(|s| *s).await;
            })
            .for_each_concurrent(16, |(name, intent)| async move {
                if let Err(e) = self.restore_binding(h, &name, known, intent).await {
                    tracing::warn!(%name, %e, "request binding needs recovery");
                    self.retry(h.clone(), name, Recovery::Binding(known.clone(), intent));
                }
            })
            .await;
        Ok(())
    }

    pub(super) async fn restore_binding(
        &self,
        h: &Bus,
        name: &str,
        known: &BTreeSet<String>,
        intent: Option<Revision>,
    ) -> Result<()> {
        // Shutdown can cancel a read, but must let a queue write finish.
        let mut stop = self.stop.subscribe();
        let doc = tokio::select! {
            biased;
            _ = stop.wait_for(|s| *s) => return Ok(()),
            result = h.doc_get(name) => match result {
                Ok(doc) => doc,
                Err(e) => return binding_error(name, e.into()),
            },
        };
        let current = doc.as_ref().map_or(Revision(0), |d| d.revision);
        if intent == Some(current) {
            self.watch_binding(h.clone(), name.into(), current);
        } else if let Some(doc) = doc
            && let Err(e) = self.queue_saved(h.as_ref(), doc, known).await
        {
            return binding_error(name, e);
        }
        Ok(())
    }

    // Wait only for unresolved writes, outside the bounded startup scan.
    // The binding is immutable once a submission wins.
    fn watch_binding(&self, h: Bus, name: String, current: Revision) {
        let worker = self.clone();
        let mut stop = self.stop.subscribe();
        self.watches.lock().unwrap().spawn(async move {
            let read = retry_unreachable(h.as_ref(), &name, || {
                after_revision(h.as_ref(), &name, current)
            });
            let row = tokio::select! {
                biased;
                _ = stop.wait_for(|s| *s) => return,
                result = read => result,
            };
            let known = BTreeSet::new();
            let result = match row {
                Ok(doc) => worker.queue_saved(h.as_ref(), doc, &known).await,
                Err(e) => Err(e),
            };
            if let Err(e) = result
                && let Err(e) = binding_error(&name, e)
            {
                tracing::warn!(%name, %e, "late request binding needs recovery");
                worker.retry(h, name, Recovery::Binding(Arc::new(known), None));
            }
        });
    }

    async fn queue_saved(&self, h: &dyn Hub, mut doc: Doc, known: &BTreeSet<String>) -> Result<()> {
        let run = doc.value["submission"].take();
        // Older bindings contain the ID and ask only.
        if run["host"] != self.lane.cfg.host {
            return Ok(());
        }
        let id = field(&run, "id")?;
        if known.contains(id) || self.intake.lock().await.contains(id) {
            return Ok(());
        }
        ensure!(doc.value["id"] == id, "binding names another run");
        // On a later attempt the run may already exist, including after
        // a lost create acknowledgement. Only resume a matching queued run.
        self.queue(h, run, false).await.map(|_| ())
    }
}

// Both discovery and its retry task reschedule only transient failures.
fn binding_error(name: &str, e: anyhow::Error) -> Result<()> {
    if unreachable(&e) {
        return Err(e);
    }
    tracing::warn!(%name, %e, "cannot restore saved submission");
    Ok(())
}

// Only an expiry marker can be replaced. An empty read after a timeout
// cannot prove the write failed. At expiry, race the exact same precondition
// with an inert marker so a refusal rules out any later commit.
async fn save_binding(h: &dyn Hub, m: &Message, name: &str, binding: Value) -> Result<Value> {
    let expired = || m.env.until.is_some_and(|t| h.clock().now() >= t);
    let winner = || async { h.doc_get(name).await?.context("missing request binding") };
    let host = field(&binding["submission"], "host")?;
    let mut expected = None;
    loop {
        // This index carries no executable work. A lost reply here is
        // safe to abandon at expiry. Replays share one key per revision.
        let intent = format!("{name}.intent.{}.{host}", expected.unwrap_or(Revision(0)));
        before_deadline(
            h,
            m,
            retry_unreachable(h, &m.env.id, || async {
                match h.doc_create(&intent, Value::Bool(true)).await {
                    Ok(_) | Err(HubError::Conflict { .. }) => Ok(()),
                    Err(e) => Err(e.into()),
                }
            }),
        )
        .await?;
        ensure!(!expired(), "late: request expired");
        let write = |value| async move {
            match expected {
                None => h.doc_create(name, value).await,
                Some(rev) => h.doc_update(name, value, rev).await,
            }
        };
        let resolve = || async {
            let late = expired();
            let value = if late {
                json!({"expired":true})
            } else {
                binding.clone()
            };
            match write(value).await {
                Ok(_) if late => bail!("late: request expired"),
                Ok(_) => Ok(None),
                Err(HubError::Conflict { .. }) => Ok(Some(winner().await?)),
                Err(e) => Err(e.into()),
            }
        };
        let saved = match write(binding.clone()).await {
            Ok(_) => return Ok(binding),
            Err(HubError::Conflict { .. }) => {
                before_deadline(h, m, retry_unreachable(h, &m.env.id, winner)).await?
            }
            Err(HubError::Unreachable { .. }) => {
                let start = h.clock().now();
                match h.doc_get(name).await {
                    Ok(Some(doc)) if Some(doc.revision) != expected => doc,
                    Ok(_) | Err(HubError::Unreachable { .. }) => {
                        let Some(doc) = retry_failed(h, &m.env.id, start, resolve).await? else {
                            return Ok(binding);
                        };
                        doc
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            Err(e) => return Err(e.into()),
        };
        if saved.value["expired"] != true {
            return Ok(saved.value);
        }
        expected = Some(saved.revision);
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
    let mut first = save_binding(h, m, &name, binding).await?;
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
