//! One answer per rebuild request. Keep the checked change before touching
//! the target, then remember the revision that the target write returned.
use super::*;
use hgl_ai_kit::Revision;
use serde::{Deserialize, Serialize};

// Service::record writes the full before/after pair to KV and publishes
// that same record inside an EVT envelope. Both must fit before the CAS.
fn check_rebuild_record(
    hub: &dyn Hub,
    req: &Message,
    ov: &Override,
    changed: Changed,
) -> Result<Changed> {
    use hgl_ai_kit::{
        Draft,
        hub::nats::{MAX_DOC_BYTES, MAX_MESSAGE_BYTES},
        way::{Outcome, Record},
    };
    let record = Record {
        request: req.env.id.clone(),
        by: req.env.sender.clone(),
        way: ov.way.clone(),
        item: ov.item.clone(),
        reason: ov.reason.clone(),
        thread: ov.thread.clone(),
        outcome: Outcome::Done,
        refusal: None,
        changed,
    };
    let body = serde_json::to_value(&record)?;
    ensure!(
        serde_json::to_vec(&body)?.len() <= MAX_DOC_BYTES,
        "rebuild record exceeds the document limit"
    );
    // The kit chooses the claim's event id. Reserve the full id allowed
    // by envelope.v1 and the widest possible revision.
    let (env, body) = Draft::new("evt.state.override", body)
        .v(1)
        .id("x".repeat(160))
        .stamp("state", hub.clock().as_ref());
    let event = Message {
        env,
        body,
        place: Place::new(EVENTS, 0),
    };
    ensure!(
        event.encode().len() <= MAX_MESSAGE_BYTES,
        "rebuild record exceeds the event limit"
    );
    Ok(record.changed)
}

#[derive(Serialize, Deserialize)]
struct Repair {
    key: String,
    expected: Option<Revision>,
    change: Changed,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refusal: Option<String>,
}

fn journal(id: &str) -> String {
    format!("doc.state.rebuild.{id}")
}

impl Repair {
    fn refused(key: &str, why: &anyhow::Error) -> Self {
        Self {
            key: key.into(),
            expected: None,
            change: Changed::default(),
            refusal: Some(why.to_string()),
        }
    }

    async fn prepare(
        hub: &dyn Hub,
        req: &Message,
        ov: &Override,
        key: &str,
        picture: &Picture,
    ) -> Result<Self> {
        ensure!(
            !days::past(key, hub.clock().now()),
            "{}",
            days::left_alone(key)
        );
        let value: &Value = picture.docs.get(key).context("no events for that key")?;
        let old = hub.doc_get(key).await?;
        ensure!(
            old.as_ref()
                .and_then(|d| d.value["folded"]["place"].as_u64())
                <= Some(picture.through),
            "newer fold already published"
        );
        let expected = old.as_ref().map(|d| d.revision);
        let mut change = check_rebuild_record(
            hub,
            req,
            ov,
            Changed {
                before: old.map(|d| d.value),
                after: Some(value.clone()),
                revision: Some(u64::MAX),
                ..Default::default()
            },
        )?;
        // An intact target already has its final revision.
        change.revision = if change.before == change.after {
            expected.map(|r| r.0)
        } else {
            None
        };
        Ok(Self {
            key: key.into(),
            expected,
            change,
            refusal: None,
        })
    }

    fn pending(&self) -> bool {
        self.refusal.is_none() && self.change.revision.is_none()
    }

    fn answer(self) -> Result<Changed> {
        if let Some(why) = self.refusal {
            anyhow::bail!("{why}");
        }
        ensure!(self.change.revision.is_some(), "unfinished repair");
        Ok(self.change)
    }

    // The owner and a successor may both finish the same pending write.
    // Only one target CAS can win. A later projection can replace it only
    // once its exact revision is durable in the journal.
    async fn write_target(&mut self, hub: &dyn Hub) -> Result<()> {
        let after = self
            .change
            .after
            .as_ref()
            .context("missing rebuild value")?;
        let write = match self.expected {
            Some(old) => hub.doc_update(&self.key, after.clone(), old).await,
            None => hub.doc_create(&self.key, after.clone()).await,
        };
        match write {
            Ok(written) => self.change.revision = Some(written.0),
            Err(err) => {
                let current = hub.doc_get(&self.key).await?;
                if let Some(doc) = current.as_ref().filter(|d| d.value == *after) {
                    self.change.revision = Some(doc.revision.0);
                } else if current.as_ref().map(|d| d.revision) != self.expected {
                    // The target CAS is fenced. If another finisher already
                    // recorded success, its journal revision wins below.
                    self.refusal = Some("rebuild target moved on".into());
                } else {
                    return Err(err.into());
                }
            }
        }
        Ok(())
    }

    // The writer CAS chose whether to apply or reject. Every successor
    // must finish that choice before dropping the recovery pointer.
    async fn finish(
        mut self,
        hub: &dyn Hub,
        name: &str,
        at: Revision,
        reject: bool,
    ) -> Result<Self> {
        if !self.pending() {
            return Ok(self);
        }
        if reject {
            self.refusal = Some("rebuild target moved on".into());
        } else {
            self.write_target(hub).await?;
        }
        match hub.doc_update(name, serde_json::to_value(&self)?, at).await {
            Ok(_) => Ok(self),
            Err(HubError::Conflict { .. }) => {
                let winner = hub
                    .doc_get(name)
                    .await?
                    .context("missing rebuild journal")?;
                Ok(serde_json::from_value(winner.value)?)
            }
            Err(err) => Err(err.into()),
        }
    }
}

// Preserve the pending request across the generation change. Merely reading
// the old target cannot fence a write already in flight on the old owner.
pub(super) async fn claim_writer(hub: &dyn Hub, preparing: bool) -> Result<Revision> {
    let next = if preparing {
        json!({"preparing":true})
    } else {
        json!({"fold":saved::FOLD})
    };
    let Some(writer) = hub.doc_get(WRITER).await? else {
        return Ok(hub.doc_create(WRITER, next).await?);
    };
    // A build that knows no saved picture claims without a fold, and can have
    // written every document by its own. Only a full read mends those.
    if !preparing && writer.value["fold"] != saved::FOLD {
        saved::discard(hub).await?;
    }
    // Preparations only read the fold. Share this generation so two
    // redeliveries cannot continually invalidate each other's replay.
    // Installing a target write below still requires an exclusive CAS.
    if preparing && writer.value == next {
        return Ok(writer.revision);
    }
    let Some(id) = writer.value["rebuild"].as_str() else {
        return Ok(hub.doc_update(WRITER, next, writer.revision).await?);
    };
    let name = journal(id);
    let reject = writer.value["reject"] == true;
    let claimed = hub
        .doc_update(WRITER, writer.value, writer.revision)
        .await?;
    let saved = hub
        .doc_get(&name)
        .await?
        .context("missing rebuild journal")?;
    let repair: Repair = serde_json::from_value(saved.value)?;
    repair.finish(hub, &name, saved.revision, reject).await?;
    Ok(hub.doc_update(WRITER, next, claimed).await?)
}

pub(super) async fn run(hub: &dyn Hub, req: &Message, ov: &Override) -> Result<Changed> {
    let key = ov.item.id.as_deref().context("missing rebuild key")?;
    let name = journal(&req.env.id);
    // The kit treats every returned refusal as permanent. A failed write
    // can only propose a refusal. It must win the journal create, or help
    // the request that did. An installed write stays pending until its
    // conditional target write or its refusal has been recorded.
    let mut failure = None;
    loop {
        match attempt(hub, req, ov, key, &name, failure.as_ref()).await {
            Ok(repair) => return repair.answer(),
            Err(err) => match err.downcast_ref::<HubError>() {
                Some(HubError::Conflict { .. }) => continue,
                // JetStream can reject an operation while connected. No
                // hub error proves that a competing attempt did not act.
                Some(_) => failure = Some(err),
                None => return Err(err),
            },
        }
    }
}

async fn attempt(
    hub: &dyn Hub,
    req: &Message,
    ov: &Override,
    key: &str,
    name: &str,
    failure: Option<&anyhow::Error>,
) -> Result<Repair> {
    // The kit binds this id to the full request. Only a terminal answer
    // is safe to use without first taking over any in-flight target CAS.
    if let Some(saved) = hub.doc_get(name).await? {
        let repair: Repair = serde_json::from_value(saved.value)?;
        ensure!(repair.key == key, "rebuild key changed");
        if !repair.pending() {
            return Ok(repair);
        }
    } else if let Some(why) = failure {
        let refusal = Repair::refused(key, why);
        hub.doc_create(name, serde_json::to_value(&refusal)?)
            .await?;
        return Ok(refusal);
    }

    let writer = claim_writer(hub, true).await?;
    let mut picture = Picture::default();
    // The kit answers no health while a request of it runs, so only the log
    // tells of this one.
    let quiet = Reading::default();
    quiet.whole(&format!("a rebuild of {key} was asked for"), Some(req));
    replay(hub, &mut picture, None, None, &quiet).await?;
    // A competing delivery could have finished after our first read.
    // Even preflight refusals must win the same create as repairs.
    let (repair, at) = match hub.doc_get(name).await? {
        Some(saved) => (
            serde_json::from_value::<Repair>(saved.value)?,
            saved.revision,
        ),
        None => {
            let candidate = Repair::prepare(hub, req, ov, key, &picture)
                .await
                .unwrap_or_else(|e| Repair::refused(key, &e));
            if !owns(hub, writer.0).await? {
                return Err(HubError::Conflict {
                    key: WRITER.into(),
                    expected: writer.0,
                }
                .into());
            }
            let at = hub
                .doc_create(name, serde_json::to_value(&candidate)?)
                .await?;
            (candidate, at)
        }
    };
    ensure!(repair.key == key, "rebuild key changed");
    if !repair.pending() {
        return Ok(repair);
    }
    // A late event-index commit can give two readers of one generation
    // different pictures. A mismatch must exclude an older install, just
    // as a successful install must exclude a competing refusal.
    let reject = picture.docs.get(key).map(Arc::as_ref) != repair.change.after.as_ref();
    let decision = json!({"rebuild": req.env.id, "reject": reject});
    hub.doc_update(WRITER, decision, writer).await?;
    repair.finish(hub, name, at, reject).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::{Unit, hub::memory::MemoryHub};

    // `override.state.v1` does not take a day's key yet, so this goes past
    // the check of the request.
    #[tokio::test]
    async fn a_day_is_folded_again_while_its_events_are_kept_and_then_left_alone() {
        let (bus, clock) = MemoryHub::scripted();
        let c = Ctx {
            unit: "state".into(),
            hub: Arc::new(bus.connect("state")),
        };
        let hub = c.hub.as_ref();
        let rolled = Message::decode(
            include_bytes!(
                "../../../contracts/deploy/evt.deploy.rolled.v1.examples/ok/rolled.json"
            ),
            Place::new(EVENTS, 1).with_accepted_at(hub.clock().now()),
        )
        .unwrap();
        let p = Projector::default();
        assert_eq!(p.handle(&c, &rolled).await, Handled::Done);
        let key = "doc.state.day.2026-12-18";
        let good = hub.doc_get(key).await.unwrap().unwrap();
        let mut bad = good.value.clone();
        bad["lines"] = json!([]);
        let ask = |id: &str| {
            let mut req: Value = serde_json::from_str(include_str!(
                "../../../contracts/state/override.state.v1.examples/ok/rebuild.json"
            ))
            .unwrap();
            req["env"]["id"] = json!(id);
            req["body"]["item"]["id"] = json!(key);
            let req =
                Message::decode(&serde_json::to_vec(&req).unwrap(), Place::new("REQ", 1)).unwrap();
            let ov: Override = serde_json::from_value(req.body.clone()).unwrap();
            (req, ov)
        };

        hub.doc_update(key, bad.clone(), good.revision)
            .await
            .unwrap();
        clock.advance(chrono::Duration::days(14));
        let (req, ov) = ask("inside");
        let change = p.rebuild(hub, &req, &ov).await.unwrap();
        assert_eq!(change.before, Some(bad.clone()));
        assert_eq!(change.after, Some(good.value.clone()));
        let kept = hub.doc_get(key).await.unwrap().unwrap();
        assert_eq!(kept.value, good.value);

        hub.doc_update(key, bad.clone(), kept.revision)
            .await
            .unwrap();
        clock.advance(chrono::Duration::seconds(1));
        let (req, ov) = ask("outside");
        let why = p.rebuild(hub, &req, &ov).await.unwrap_err().to_string();
        assert!(
            why.contains("14 days") && why.contains("2026-12-18"),
            "{why}"
        );
        assert_eq!(hub.doc_get(key).await.unwrap().unwrap().value, bad);
    }
}
