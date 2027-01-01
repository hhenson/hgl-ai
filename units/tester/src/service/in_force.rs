//! Whether the result of a run still counts. The builder writes `replaced` on a build, and
//! `fresh` on a run, at any time, and each result that states that work then counts for
//! nothing (`doc.builder.build.v2`, `doc.tester.run.v2`). The lane refuses such work before
//! a run fetches it. Here it is looked for again before a result is reused, saved or sent.
use super::*;

async fn read(h: &dyn Hub, prefix: &str, id: &Value) -> Result<Value> {
    let Some(id) = id.as_str() else {
        return Ok(Value::Null);
    };
    // An unreadable name would be tried without end.
    if crate::build::check_build_id(id).is_err() {
        return Ok(Value::Null);
    }
    let doc = h.doc_get(&format!("{prefix}{id}")).await?;
    Ok(doc.map_or(Value::Null, |d| d.value))
}

/// The same for the builds that the run `r` itself tested, and those whose work they are.
async fn tested(h: &dyn Hub, r: &Value) -> Result<Option<String>> {
    for k in ["build", "for"] {
        let build = read(h, lane::BUILDS, &r[k]).await?;
        let maker = read(h, lane::BUILDS, &build["reused"]["from"]).await?;
        let why = lane::replaced(&build).or_else(|| lane::source_replaced(&build, &maker));
        if why.is_some() {
            return Ok(why);
        }
    }
    Ok(None)
}

/// Why the result of the run `r` counts for nothing, if it does. `from` is the run whose
/// result it states, which had a build of its own. The run needed each record at its
/// start, so one that is gone by now says nothing.
pub(super) async fn why(h: &dyn Hub, r: &Value, from: &Value) -> Result<Option<String>> {
    if let Some(why) = tested(h, r).await? {
        return Ok(Some(why));
    }
    reused(h, from).await
}

async fn reused(h: &dyn Hub, from: &Value) -> Result<Option<String>> {
    let leader = read(h, PREFIX, from).await?;
    if !leader["replaced"].is_null() {
        return Ok(Some("the test run that it reuses is replaced".into()));
    }
    tested(h, &leader).await
}

/// The IDs that the retry of the gate run `id` can have, in the order in which they are tried.
fn retry_ids(id: &str) -> Result<impl Iterator<Item = String>> {
    let (stamp, _) = id.rsplit_once('-').context("invalid run id")?;
    let hash = crate::lane::digest(format!("{id}:withheld-gate").as_bytes());
    Ok((0..(1 << 24)).map(move |offset| format!("{stamp}-{:06x}", (hash + offset) & 0xffffff)))
}

/// The retry that an earlier tester queued for its gate run `r`, if it did. That one starts
/// nothing any more, and its write can come after the start of this one read the runs. It
/// starts here, unless `r` is closed: then the caller ends both.
pub(super) async fn take_retry(worker: &Worker, h: &dyn Hub, r: &Value) -> Result<Option<String>> {
    if r["purpose"] != "gate" {
        return Ok(None);
    }
    let id = field(r, "id")?;
    for next in retry_ids(id)? {
        let mut intake = worker.intake.lock().await;
        let Some(row) = h.doc_get(&key(&next)).await? else {
            return Ok(None);
        };
        if row.value["withheld_gate"] == id {
            if !closed_before(h, &row.value).await? {
                worker.register(&mut intake, &next, &row.value);
            }
            return Ok(Some(next));
        }
    }
    Ok(None)
}

/// Whether `r` is the retry of a gate run that is closed. A closure ends the runs that its
/// tester knows, and an earlier tester can have written this one unseen. So it ends too,
/// also where the task is open again.
pub(super) async fn closed_before(h: &dyn Hub, r: &Value) -> Result<bool> {
    let gate = read(h, PREFIX, &r["withheld_gate"]).await?;
    Ok(gate["closed"] == true)
}

/// Refuse to begin such a retry, and record that it is closed.
pub(super) async fn check_gate(h: &dyn Hub, r: &Value) -> Result<()> {
    if closed_before(h, r).await? {
        publish::mark(h, field(r, "id")?, "closed").await?;
        bail!("ended");
    }
    Ok(())
}

async fn retry_gate(worker: &Worker, h: &dyn Hub, r: &Value, id: &str) -> Result<()> {
    // A successful create both queues the retry and binds its ID to the old run.
    // On recovery, probe in the same order until that record is found. Advance
    // only past a confirmed foreign record, including after a create conflict.
    for next in retry_ids(id)? {
        let mut retry = plan::repeat(h, &worker.lane.cfg.host, &next, r);
        // This is work from the original build event. The private link identifies
        // recovery without using the stamps reserved for an explicit again request.
        retry["withheld_gate"] = id.into();
        Worker::check_submission(&retry)?;
        let _queue = worker.queues.get(next.clone()).acquire_owned().await?;
        let mut intake = worker.intake.lock().await;
        let mut creating = None;
        let existing = if intake.reserved.contains(&next) {
            // A peer can have taken the ID before a local replacement committed.
            let row = h.doc_get(&key(&next)).await?;
            Some(row.context("gate retry id is reserved")?)
        } else {
            creating = worker.begin_write(&mut intake, &next, &retry, None);
            drop(intake);
            let existing = match h.doc_create(&key(&next), retry.clone()).await {
                Ok(_) => None,
                Err(HubError::Conflict { .. }) => Some(get(h, &next).await?),
                Err(e) => return Err(e.into()),
            };
            intake = worker.intake.lock().await;
            existing
        };
        // A lost reply can leave an earlier writer's marker at this task
        // and ID. Only a matching retry may consume it.
        let saved = if let Some(row) = &existing {
            if row.value["withheld_gate"] != id {
                continue;
            }
            Worker::check_replay(&row.value, &retry)?;
            &row.value
        } else {
            &retry
        };
        worker.register_create(&mut intake, creating, &next, saved);
        return Ok(());
    }
    bail!("gate retry id space exhausted")
}

/// Keep the saved outcome, which may already have been stated by the run end.
pub(super) async fn withheld(worker: &Worker, h: &dyn Hub, r: &Value) -> Result<bool> {
    let id = field(r, "id")?;
    let build = tested(h, r).await?;
    let source = if build.is_none() {
        reused(h, &r["reused"]["from"]).await?
    } else {
        None
    };
    let fence = worker.fenced(h, r).await?;
    // Read last and anew: `fresh` can have written it since `r` was read.
    let own = get(h, id).await?.value;
    let replaced = !own["replaced"].is_null();
    if build.is_none()
        && source.is_some()
        && !replaced
        && own["sent_verdict"] != true
        && r["purpose"] == "gate"
        && r["asked"]["event"]["kind"] == "evt.builder.built"
        && r["asked"]["event"]["build"] == r["build"]
        && !kept::handed(h, r).await?
    {
        retry_gate(worker, h, r, id).await?;
    }
    let Some(why) = build
        .or(source)
        .or_else(|| fence.then(|| "its Ready is fenced for a rebuild".into()))
        .or_else(|| replaced.then(|| "the test run is replaced".into()))
    else {
        return Ok(false);
    };
    tracing::info!(%id, %why, "a saved result is withheld");
    amend(h, id, |r| {
        r["reason"] = format!("withheld: {why}").into();
        r["published"] = true.into();
        Ok(true)
    })
    .await?;
    Ok(true)
}
