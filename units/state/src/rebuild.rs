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
    async fn prepare(
        hub: &dyn Hub,
        req: &Message,
        ov: &Override,
        key: &str,
        picture: &Picture,
    ) -> Result<Self> {
        let value = picture.docs.get(key).context("no events for that key")?;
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
    async fn finish(
        mut self,
        hub: &dyn Hub,
        name: &str,
        at: Revision,
        takeover: bool,
    ) -> Result<Self> {
        if !self.pending() {
            return Ok(self);
        }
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
        match hub.doc_update(name, serde_json::to_value(&self)?, at).await {
            Ok(_) => Ok(self),
            Err(HubError::Conflict { .. }) => {
                let winner = hub
                    .doc_get(name)
                    .await?
                    .context("missing rebuild journal")?;
                Ok(serde_json::from_value(winner.value)?)
            }
            // The caller can report a completed mutation even if stamping
            // failed. A takeover must leave the pointer until it is durable.
            Err(_) if !takeover && self.change.revision.is_some() => Ok(self),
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
        json!({})
    };
    let Some(writer) = hub.doc_get(WRITER).await? else {
        return Ok(hub.doc_create(WRITER, next).await?);
    };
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
    let claimed = hub
        .doc_update(WRITER, writer.value, writer.revision)
        .await?;
    let saved = hub
        .doc_get(&name)
        .await?
        .context("missing rebuild journal")?;
    let repair: Repair = serde_json::from_value(saved.value)?;
    repair.finish(hub, &name, saved.revision, true).await?;
    Ok(hub.doc_update(WRITER, next, claimed).await?)
}

pub(super) async fn run(hub: &dyn Hub, req: &Message, ov: &Override) -> Result<Changed> {
    let key = ov.item.id.as_deref().context("missing rebuild key")?;
    let name = journal(&req.env.id);
    let result = attempt(hub, req, ov, key, &name).await;
    // A transport error can leave a prepared or completed change behind.
    // Re-enter through the journal before the kit records a refusal.
    if result.as_ref().is_err_and(|e| e.is::<HubError>()) && hub.doc_get(&name).await?.is_some() {
        return attempt(hub, req, ov, key, &name).await;
    }
    result
}

async fn attempt(
    hub: &dyn Hub,
    req: &Message,
    ov: &Override,
    key: &str,
    name: &str,
) -> Result<Changed> {
    // The kit binds this id to the full request. Only a terminal answer
    // is safe to use without first taking over any in-flight target CAS.
    loop {
        if let Some(saved) = hub.doc_get(name).await? {
            let repair: Repair = serde_json::from_value(saved.value)?;
            ensure!(repair.key == key, "rebuild key changed");
            if !repair.pending() {
                return repair.answer();
            }
        }
        let writer = match claim_writer(hub, true).await {
            Err(e) if writer_conflict(&e) => continue,
            result => result?,
        };
        let mut picture = Picture::default();
        replay(hub, &mut picture, None, None).await?;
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
                    .unwrap_or_else(|e| Repair {
                        key: key.into(),
                        expected: None,
                        change: Changed::default(),
                        refusal: Some(e.to_string()),
                    });
                if !owns(hub, writer.0).await? {
                    continue;
                }
                match hub
                    .doc_create(name, serde_json::to_value(&candidate)?)
                    .await
                {
                    Ok(at) => (candidate, at),
                    Err(HubError::Conflict { .. }) => continue,
                    Err(err) => return Err(err.into()),
                }
            }
        };
        ensure!(repair.key == key, "rebuild key changed");
        if !repair.pending() {
            return repair.answer();
        }
        if !owns(hub, writer.0).await? {
            continue;
        }
        ensure!(
            picture.docs.get(key) == repair.change.after.as_ref(),
            "rebuild target moved on"
        );
        match hub
            .doc_update(WRITER, json!({"rebuild":req.env.id}), writer)
            .await
        {
            Ok(_) => return repair.finish(hub, name, at, false).await?.answer(),
            Err(HubError::Conflict { .. }) => continue,
            Err(err) => return Err(err.into()),
        }
    }
}

fn writer_conflict(error: &anyhow::Error) -> bool {
    matches!(error.downcast_ref::<HubError>(), Some(HubError::Conflict { key, .. }) if key == WRITER)
}
