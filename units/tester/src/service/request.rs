//! Only the read phase can be cancelled at expiry. After a binding may
//! have committed, resolve the write and finish the saved submission.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use hgl_ai_kit::hub::Seat;
use std::collections::BTreeMap;

const RUN: &str = "doc.tester.request.";
const AGAIN: &str = "doc.tester.again.";
pub(super) const MAX_READS: usize = 16;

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

/// The deadline passed before this delivery had saved the request.
#[derive(Debug, thiserror::Error)]
#[error("late: request expired")]
struct Late;

pub(super) async fn before_deadline<T>(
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
        _ = clock.until(end) => Err(Late.into()),
        result = read => {
            if clock.now() >= end {
                return Err(Late.into());
            }
            result
        }
    }
}

/// A worker reads the logs of its own task's runs alone (hgl-ai#4334). `run` is the record
/// that it names: one that reuses another task's work is still its own.
fn check_reader(m: &Message, run: &Value) -> Result<()> {
    let Some(Seat::Worker { repo, issue, .. }) = m.env.from_seat() else {
        return Ok(());
    };
    ensure!(
        !crate::asker::from_bridge(&m.env.sender)
            || task(run) == Some(json!({"repo":repo,"issue":issue})),
        "no run of your task {repo}#{issue}: a worker reads the logs of its own task alone, \
         and a reused result under the ID of the run of its own task"
    );
    Ok(())
}

impl Worker {
    pub(super) async fn request(&self, h: &dyn Hub, m: &Message) -> Result<Reply> {
        if m.env.kind == "req.tester.cancel" {
            return self.cancel_work(h, m).await;
        }
        if m.env.kind == "req.tester.log" {
            return before_deadline(
                h,
                m,
                retry_unreachable(h, &m.env.id, || self.log_reply(h, m)),
            )
            .await;
        }
        let run = match self.bind_request(h, m).await {
            // The kit gives a request taken in time again, however late.
            // Its saved submission keeps its answer. No new one is made.
            Err(e) if e.is::<Late>() => saved_submission(h, m).await?.ok_or(e)?,
            Err(e) if m.env.kind == "req.tester.again" => {
                // The source can change after the retry was accepted.
                let saved = retry_unreachable(h, &m.env.id, || async {
                    Ok(h.doc_get(&binding_name(m)).await?)
                })
                .await?;
                let saved = saved.filter(|doc| doc.value["expired"] != true).ok_or(e)?;
                submission_of(m, saved.value)?
            }
            run => run?,
        };
        self.submit_bound(h, run).await
    }

    async fn bind_request(&self, h: &dyn Hub, m: &Message) -> Result<Value> {
        let plan = before_deadline(
            h,
            m,
            retry_unreachable(h, &m.env.id, || self.plan_request(h, m)),
        )
        .await?;
        let (id, _) = Self::check_submission(&plan)?;
        bind(h, m, id, &plan).await
    }

    async fn log_reply(&self, h: &dyn Hub, m: &Message) -> Result<Reply> {
        let d = get(h, field(&m.body, "id")?).await?;
        check_reader(m, &d.value)?;
        let leader = get(h, work(&d.value)).await?.value;
        ensure!(
            self.owns(&leader),
            "the log is on tester {}",
            leader["host"].as_str().unwrap_or("unknown")
        );
        let gone = || Reply::value(json!({"gone":"with-task","task":task(&leader)}));
        if leader["gone"] == true {
            return Ok(gone());
        }
        let id = field(&leader, "id")?;
        match self.lane.log(&leader, &m.body) {
            Ok(bytes) => Ok(Reply::value(json!({"data":STANDARD.encode(bytes)}))),
            Err(e) => {
                // Closure removes the output first, one file after another, and marks the run
                // after. Its tombstone is older than both. What the files that are left show
                // to be a wrong request is still told. A task can be open again: then only the runs that
                // the closure found are gone with it.
                if let Some(t) = task(&leader)
                    && (e.is::<crate::log::Gone>() || !self.lane.has_output(id)?)
                    && (leader["closed"] == true || closing::is_closed(h, &t).await?)
                {
                    return Ok(gone());
                }
                Err(e)
            }
        }
    }

    async fn plan_request(&self, h: &dyn Hub, m: &Message) -> Result<Value> {
        let run = match m.env.kind.as_str() {
            "req.tester.run" => plan::request(h, &self.lane, m).await?,
            "req.tester.again" => {
                let old = get(h, field(&m.body, "id")?).await?.value;
                self.check_repeat(h, &old).await?;
                let leader = get(h, work(&old)).await?;
                ensure!(
                    !pending(&old) && (!judged(&old) || leader.value["replaced"].is_object()),
                    "run is still in force{}",
                    past(&old)
                );
                if let Some(why) = self.ready_taken(h, &old).await? {
                    bail!(why);
                }
                let mut r = plan::repeat(h, &self.lane.cfg.host, &next_id(m, "again"), &old);
                if m.env.sender == "coordinator" {
                    if let Some(reason) = cancel::reason(h, &old).await? {
                        bail!(reason);
                    }
                    ensure!(
                        !old["steps"]
                            .as_array()
                            .is_some_and(|rows| rows.iter().any(|step| step["status"] == "fail")),
                        "a test step failed"
                    );
                    r["automatic_retry"] = true.into();
                    if let Some(left) = plan::resume::remaining(&old) {
                        r["retry_steps"] = json!(left);
                    } else if plan::resume::unscheduled(&old) {
                        r["retry_steps"] = old["retry_steps"].clone();
                    }
                }
                r["retry_of"] = old["id"].clone();
                r["retry_request"] = m.env.id.clone().into();
                self.date_ready(h, &mut r).await?;
                r
            }
            _ => bail!("unknown request"),
        };
        self.check_here(h, m, &run)?;
        // A refused collision must not leave work for startup to resurrect.
        let id = field(&run, "id")?;
        ensure!(
            !self.intake.lock().await.reserved.contains(id),
            "replacement id reserved"
        );
        Ok(run)
    }

    async fn submit_bound(&self, h: &dyn Hub, run: Value) -> Result<Reply> {
        let id = field(&run, "id")?;
        retry_unreachable(h, id, || self.submit(h, run.clone())).await
    }

    // Startup does not wait for the kit to give an unfinished request again.
    // Each binding gets one attempt here. A missing reply must not hold
    // up dispatch or prevent the kit service from starting.
    pub(super) async fn restore_requests(&self, h: &Bus, known: Arc<BTreeSet<String>>) {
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
                // These prefixes are fixed. JetStream consumer exhaustion
                // surfaces as Invalid here, before any binding is decoded.
                // Retry the listing without parsing transport error text.
                Err(e @ HubError::Invalid(_)) => return Err(e.into()),
                Err(e) => return binding_error(prefix, e.into()),
            },
        };
        // Bound outstanding hub calls independently of test execution
        // slots. One slow binding cannot monopolize the scan.
        futures::stream::iter(binding_keys(names, &self.lane.cfg.host))
            .take_until(async {
                let _ = stop.wait_for(|s| *s).await;
            })
            .for_each_concurrent(MAX_READS, |(name, intent)| async move {
                let snapshot = match self.restore_binding(h.as_ref(), &name, known, intent).await {
                    Ok(Some(())) => return,
                    // A later submission can use the normal queue collision
                    // checks. Don't pin all startup rows for an abandoned key.
                    Ok(None) => Arc::default(),
                    Err(e) => {
                        tracing::warn!(%name, %e, "request binding needs recovery");
                        known.clone()
                    }
                };
                self.retry(h.clone(), name, Recovery::Binding(snapshot, intent));
            })
            .await;
        Ok(())
    }

    pub(super) async fn restore_binding(
        &self,
        h: &dyn Hub,
        name: &str,
        known: &BTreeSet<String>,
        intent: Option<Revision>,
    ) -> Result<Option<()>> {
        // An index may be all that was sent. Recheck on the recovery
        // clock without dedicating a pull consumer to an absent write.
        // Share the read limit across both scans and all later attempts.
        let mut stop = self.stop.subscribe();
        let read = async {
            let _permit = self.binding_reads.acquire().await?;
            Ok(h.doc_get(name).await?)
        };
        let doc = tokio::select! {
            biased;
            _ = stop.wait_for(|s| *s) => return Ok(Some(())),
            result = read => match result {
                Ok(doc) => doc,
                Err(e) => return binding_error(name, e).map(Some),
            },
        };
        let current = doc.as_ref().map_or(Revision(0), |d| d.revision);
        if intent == Some(current) {
            return Ok(None);
        }
        // Once a binding lands, let its queue write finish even on stop.
        if let Some(doc) = doc
            && let Err(e) = self.queue_saved(h, name, doc, known).await
        {
            return binding_error(name, e).map(Some);
        }
        Ok(Some(()))
    }

    async fn queue_saved(
        &self,
        h: &dyn Hub,
        name: &str,
        mut doc: Doc,
        known: &BTreeSet<String>,
    ) -> Result<()> {
        let run = doc.value["submission"].take();
        // Another host's run is its own to queue, and an expiry marker holds none.
        if !self.owns(&run) {
            return Ok(());
        }
        let id = field(&run, "id")?;
        if known.contains(id) || self.intake.lock().await.reserved.contains(id) {
            return Ok(());
        }
        ensure!(doc.value["id"] == id, "binding names another run");
        if let Some(request_id) = name.strip_prefix(AGAIN) {
            let ask = &doc.value["ask"];
            ensure!(
                ask["env"]["id"] == request_id && ask["env"]["kind"] == "req.tester.again",
                "request id names another retry"
            );
            check_retry(&run, field(&ask["body"], "id")?, request_id)?;
        }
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
        if expired() {
            return Err(Late.into());
        }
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
                Ok(_) if late => Err(Late.into()),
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

fn binding_name(m: &Message) -> String {
    let again = m.env.kind == "req.tester.again";
    format!("{}{}", if again { AGAIN } else { RUN }, m.env.id)
}

// A renewed delivery can change its clock, deadline and inbox. The kit names
// the host in the copy that it passes on, and holds an asker to its own.
fn ask(m: &Message) -> Value {
    json!({"env":unrouted(m.env.fixed()),"body":m.body})
}
fn unrouted(mut env: Value) -> Value {
    if let Some(env) = env.as_object_mut() {
        env.remove("host");
    }
    env
}

// A run already contains its request. Only again needs a separate copy of the ask.
async fn bind(h: &dyn Hub, m: &Message, proposed: &str, plan: &Value) -> Result<Value> {
    let mut binding = json!({"id":proposed,"submission":plan});
    if m.env.kind == "req.tester.again" {
        binding["ask"] = ask(m);
    }
    ensure!(
        serde_json::to_vec(&binding)?.len() <= hgl_ai_kit::hub::nats::MAX_DOC_BYTES,
        "binding exceeds hub document limit"
    );
    let first = save_binding(h, m, &binding_name(m), binding).await?;
    submission_of(m, first)
}

/// The submission that a binding holds, if it is for this ask.
fn submission_of(m: &Message, mut first: Value) -> Result<Value> {
    let id = field(&first, "id")?.to_owned();
    let run = first["submission"].take();
    let saved = if first["ask"].is_object() {
        let mut saved = first["ask"].take();
        saved["env"] = unrouted(saved["env"].take());
        saved
    } else {
        let original = &run["asked"]["request"];
        let env: hgl_ai_kit::Envelope = serde_json::from_value(original["env"].clone())?;
        json!({"env":unrouted(env.fixed()), "body":original["body"]})
    };
    if m.env.kind == "req.tester.again" {
        ensure!(saved == ask(m), "request id names another retry");
        check_retry(&run, field(&m.body, "id")?, &m.env.id)?;
    } else {
        // The asker of a run names it.
        ensure!(
            saved == ask(m) && m.body["id"] == id,
            "request id names another run"
        );
    }
    ensure!(run["id"] == id, "binding names another run");
    Ok(run)
}

fn check_retry(run: &Value, source: &str, request_id: &str) -> Result<()> {
    ensure!(
        run["retry_of"] == source && run["retry_request"] == request_id,
        "submission is for another retry"
    );
    Ok(())
}

/// What an earlier delivery of a late request saved. An absent binding or an
/// expiry marker leaves nothing to answer with. The write of an earlier
/// delivery can still be on its way to either of these, so a marker on the
/// same precondition shuts it out before the request is refused. If that write
/// won, it is the answer.
async fn saved_submission(h: &dyn Hub, m: &Message) -> Result<Option<Value>> {
    let name = binding_name(m);
    let settle = || async {
        loop {
            let before = match h.doc_get(&name).await? {
                None => None,
                Some(doc) if doc.value["expired"] == true => Some(doc.revision),
                saved => return Ok(saved),
            };
            let marker = json!({"expired":true});
            let written = match before {
                None => h.doc_create(&name, marker).await,
                Some(rev) => h.doc_update(&name, marker, rev).await,
            };
            match written {
                Ok(_) => return Ok(None),
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
    };
    let doc = retry_unreachable(h, &m.env.id, settle).await?;
    doc.map(|d| submission_of(m, d.value)).transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::examples::{Examples, example, message};
    use hgl_ai_kit::testing::player::Player;

    #[test]
    fn a_retry_binding_holds_the_submission_for_its_own_ask() {
        let examples = Examples::new();
        let p = Player::new(&examples.roots()).unwrap();
        let mut m = message(&example(&p, "req.tester.again.v1", "coordinator.json"));
        let run_id = next_id(&m, "again");
        let binding = json!({
            "id":run_id,
            "ask":ask(&m),
            "submission":{"id":run_id,"retry_of":m.body["id"],"retry_request":m.env.id},
        });
        m.env.until = m
            .env
            .until
            .map(|until| until + chrono::Duration::seconds(60));
        m.env.reply = Some("_INBOX.coordinator.renewed".into());
        assert_eq!(
            submission_of(&m, binding.clone()).unwrap(),
            binding["submission"]
        );
        for (key, other) in [
            ("retry_of", "20261218-172240-4b5c6e"),
            ("retry_request", "another-retry"),
        ] {
            let mut wrong = binding.clone();
            wrong["submission"][key] = other.into();
            assert_eq!(
                submission_of(&m, wrong).unwrap_err().to_string(),
                "submission is for another retry",
                "{key}"
            );
        }
    }
}
