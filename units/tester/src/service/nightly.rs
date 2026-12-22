//! Commit the whole tick before the first run. A later delivery must
//! resume that selection even if the builder's inventory has changed.
use super::*;

pub(super) async fn runs(h: &dyn Hub, lane: &Lane, m: &Message) -> Result<Vec<Value>> {
    let host = &lane.cfg.host;
    let id = &m.env.id;
    let name = format!("doc.tester.nightly.{id}");
    let tick = json!({"env":m.env.fixed(),"body":m.body});
    let read = || async { Ok(h.doc_get(&name).await?) };
    let mut saved = match retry_unreachable(h, id, read).await? {
        Some(doc) => doc,
        None => {
            let runs = select(h, lane, m).await?;
            let plan = json!({"tick": tick, "host":host, "runs": runs});
            ensure!(
                serde_json::to_vec(&plan)?.len() <= hgl_ai_kit::hub::nats::MAX_DOC_BYTES,
                "nightly plan exceeds hub document limit"
            );
            match h.doc_create(&name, plan).await {
                Ok(_) => return Ok(runs),
                Err(e @ (HubError::Conflict { .. } | HubError::Unreachable { .. })) => {
                    retry_unreachable(h, id, read).await?.ok_or(e)?
                }
                Err(e) => return Err(e.into()),
            }
        }
    };
    ensure!(saved.value["tick"] == tick, "tick id names another nightly");
    ensure!(saved.value["host"] == *host, "wrong nightly host");
    Ok(serde_json::from_value(saved.value["runs"].take())?)
}

async fn select(h: &dyn Hub, lane: &Lane, m: &Message) -> Result<Vec<Value>> {
    let mut newest = std::collections::BTreeMap::new();
    for name in h.doc_keys(lane::BUILDS).await? {
        let Some(doc) = h.doc_get(&name).await? else {
            continue;
        };
        let build = doc.value;
        if build["purpose"] != "artifact"
            || build["status"] != "pass"
            || !lane::compatible(&build)
            || !build["replaced"].is_null()
            // An omission leaves the artifact incomplete, and no proof.
            || !build["without"].is_null()
        {
            continue;
        }
        // One bad document must not cost the other units their night.
        if let Err(e) = lane.check_build(&name, &build) {
            tracing::warn!(%name, %e, "build left out of the night");
            continue;
        }
        let k = (
            field(&build, "repo")?.to_owned(),
            field(&build, "unit")?.to_owned(),
        );
        let stamp = (
            field(&build, "started_at")?.to_owned(),
            field(&build, "id")?.to_owned(),
        );
        if newest.get(&k).is_none_or(|(s, _)| &stamp > s) {
            newest.insert(k, (stamp, build));
        }
    }
    // Ask for the recipes together: a builder that is away costs the tick
    // one wait, not one for each unit.
    let until = h.clock().now() + chrono::Duration::minutes(1);
    let platform = crate::build::Platform::current().context("unsupported platform")?;
    let mut runs = Vec::new();
    let read = newest.into_values().map(|((_, id), b)| async move {
        let recipe = lane::recipe(h, &b, until).await;
        (id, b, recipe)
    });
    for (build, b, recipe) in futures::future::join_all(read).await {
        match recipe {
            Ok(r) if !crate::driver::has_night_tests(&r, platform) => continue,
            Ok(_) => {}
            // The run states what is wrong with its artifact. Leaving it
            // out here would hide a night that was due.
            Err(e) => tracing::warn!(%build, %e, "night planned without its recipe"),
        }
        let id = next_id(m, &build);
        runs.push(plan::event(h, &lane.cfg.host, &id, m, &b)?);
    }
    Ok(runs)
}
