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
}

fn journal(id: &str) -> String {
    format!("doc.state.rebuild.{id}")
}

impl Repair {
    // A writer can stop after the target CAS but before saving its result.
    // The next generation settles that write before publishing a newer row.
    async fn recover(&mut self, hub: &dyn Hub, name: &str, revision: Revision) -> Result<()> {
        if self.change.revision.is_some() {
            return Ok(());
        }
        if let Some(doc) = hub.doc_get(&self.key).await?
            && Some(doc.revision) != self.expected
            && self.change.after.as_ref() == Some(&doc.value)
        {
            self.change.revision = Some(doc.revision.0);
            match hub
                .doc_update(name, serde_json::to_value(&*self)?, revision)
                .await
            {
                Ok(_) => {}
                Err(HubError::Conflict { .. }) => {
                    // A concurrent recovery can only complete this same request.
                    let saved = hub
                        .doc_get(name)
                        .await?
                        .context("missing rebuild journal")?;
                    let committed: Repair = serde_json::from_value(saved.value)?;
                    ensure!(committed.change == self.change, "different rebuild result");
                }
                Err(err) => return Err(err.into()),
            }
        }
        Ok(())
    }
}

pub(super) async fn before_takeover(hub: &dyn Hub, writer: &Value) -> Result<()> {
    if let Some(id) = writer["rebuild"].as_str() {
        let name = journal(id);
        let saved = hub
            .doc_get(&name)
            .await?
            .context("missing rebuild journal")?;
        let mut repair: Repair = serde_json::from_value(saved.value)?;
        repair.recover(hub, &name, saved.revision).await?;
    }
    Ok(())
}

pub(super) async fn run(hub: &dyn Hub, req: &Message, ov: &Override) -> Result<Changed> {
    let key = ov.item.id.as_deref().context("missing rebuild key")?;
    let name = journal(&req.env.id);
    // The kit binds this id to the full request in its claim. Its own
    // override record may still be absent when it invokes us again.
    let saved = hub.doc_get(&name).await?;
    let (mut repair, revision, writer) = if let Some(saved) = saved {
        let mut repair: Repair = serde_json::from_value(saved.value)?;
        ensure!(repair.key == key, "rebuild key changed");
        repair.recover(hub, &name, saved.revision).await?;
        if repair.change.revision.is_some() {
            return Ok(repair.change);
        }
        let picture = restore(hub, None).await?;
        ensure!(
            picture.docs.get(key) == repair.change.after.as_ref(),
            "rebuild target moved on"
        );
        (repair, saved.revision, picture.writer)
    } else {
        let mut picture = restore(hub, None).await?;
        let value = picture.docs.remove(key).context("no events for that key")?;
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
                after: Some(value),
                revision: Some(u64::MAX),
                ..Default::default()
            },
        )?;
        // A matching row needs no write. Its existing revision is already
        // the final answer, including if the kit has to redeliver.
        change.revision = if change.before == change.after {
            check_writer(hub, picture.writer).await?;
            expected.map(|r| r.0)
        } else {
            None
        };
        let repair = Repair {
            key: key.into(),
            expected,
            change,
        };
        let revision = hub
            .doc_create(&name, serde_json::to_value(&repair)?)
            .await?;
        if repair.change.revision.is_some() {
            return Ok(repair.change);
        }
        (repair, revision, picture.writer)
    };

    // Install the recovery pointer only while we own this replay. The
    // target revision also fences two deliveries of the same request.
    hub.doc_update(WRITER, json!({"rebuild":req.env.id}), Revision(writer))
        .await?;
    let after = repair
        .change
        .after
        .clone()
        .context("missing rebuild value")?;
    let result = match repair.expected {
        Some(at) => hub.doc_update(key, after, at).await,
        None => hub.doc_create(key, after).await,
    };
    match result {
        Ok(written) => {
            repair.change.revision = Some(written.0);
            // Once the target has changed, a lost journal update must not
            // turn success into refusal. The writer pointer covers that gap.
            let _ = hub.doc_update(&name, json!(repair), revision).await;
        }
        Err(err) => {
            repair.recover(hub, &name, revision).await?;
            if repair.change.revision.is_none() {
                return Err(err.into());
            }
        }
    }
    Ok(repair.change)
}
