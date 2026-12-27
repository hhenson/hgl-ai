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
        if let Some(why) = [&build, &maker].into_iter().find_map(lane::replaced) {
            return Ok(Some(why));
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

async fn retry_gate(worker: &Worker, h: &dyn Hub, r: &Value, id: &str) -> Result<()> {
    let (stamp, _) = id.rsplit_once('-').context("invalid run id")?;
    let hash = crate::lane::digest(format!("{id}:withheld-gate").as_bytes());
    // A successful create both queues the retry and binds its ID to the old run.
    // On recovery, probe in the same order until that record is found. Advance
    // only past a confirmed foreign record, including after a create conflict.
    for offset in 0..(1 << 24) {
        let next = format!("{stamp}-{:06x}", (hash + offset) & 0xffffff);
        let mut retry = plan::repeat(h, &worker.lane.cfg.host, &next, r);
        // This is work from the original build event. The private link identifies
        // recovery without using the stamps reserved for an explicit again request.
        retry["withheld_gate"] = id.into();
        Worker::check_submission(&retry)?;
        let _queue = worker.queues.get(next.clone()).acquire_owned().await?;
        let mut intake = worker.intake.lock().await;
        let mut mine = true;
        let saved = if intake.reserved.contains(&next) {
            // A peer can have taken the ID before a local replacement committed.
            h.doc_get(&key(&next))
                .await?
                .context("gate retry id is reserved")?
        } else {
            let creating = worker.begin_create(&mut intake, &next, &retry);
            drop(intake);
            let existing = match h.doc_create(&key(&next), retry.clone()).await {
                Ok(_) => None,
                Err(HubError::Conflict { .. }) => Some(get(h, &next).await?),
                Err(e) => return Err(e.into()),
            };
            intake = worker.intake.lock().await;
            mine = creating.is_none_or(|name| intake.finish_create(&name, &next));
            let Some(saved) = existing else {
                if mine {
                    worker.register(&mut intake, &next, &retry);
                }
                return Ok(());
            };
            saved
        };
        let saved = saved.value;
        if saved["withheld_gate"] != id {
            continue;
        }
        Worker::check_replay(&saved, &retry)?;
        if mine {
            worker.register(&mut intake, &next, &saved);
        }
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
    {
        retry_gate(worker, h, r, id).await?;
    }
    let Some(why) = build
        .or(source)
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
