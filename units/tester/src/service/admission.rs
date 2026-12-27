use super::*;

/// State whose result the run waits for. It runs nothing itself, so it has no
/// position. The wait goes on without the statement.
async fn wait_on(h: &dyn Hub, id: &str, run: &Value, other: &str) {
    let why = format!("{}{other} of the same build", line::WAITS_FOR_RUN);
    if let Err(e) = line::state(h, id, rescue::claim(run), None, &why).await {
        tracing::warn!(%id, %e, "could not state what the run waits for");
    }
}

/// Whether the result of `leader` can answer for the version of `r`. A gate has none. An
/// artifact or a release has one. An older tester did not save it, so such a run neither
/// gives nor takes a result.
fn same_version(leader: &Value, r: &Value) -> bool {
    let unknown = |r: &Value| {
        r["version"].is_null() && matches!(r["purpose"].as_str(), Some("artifact" | "release"))
    };
    if unknown(leader) || unknown(r) {
        return false;
    }
    leader["version"].is_null() || r["version"].is_null() || leader["version"] == r["version"]
}

pub(super) async fn admit(
    h: &dyn Hub,
    r: &Value,
    name: &str,
    cancel: &Cancel,
) -> Result<Option<(Summary, ReuseKind)>> {
    let id = field(r, "id")?;
    let mut attached = None;
    let stopped = Arc::new(tokio::sync::Notify::new());
    let wake = stopped.clone();
    let _hook = cancel.hook(move || wake.notify_one());
    loop {
        ensure!(!cancel.is_cancelled(), "ended");
        let claim = json!({"id":id});
        let write = if let Some(current) = h.doc_get(name).await? {
            let leader = field(&current.value, "id")?;
            if leader == id {
                return Ok(None);
            }
            let mut d = get(h, leader).await?;
            let mut seen = std::collections::BTreeSet::new();
            while let Some(next) = d.value["replaced"]["by"].as_str()
                && next != id
            {
                crate::build::check_build_id(next)?;
                ensure!(seen.insert(next.to_owned()), "invalid replacement chain");
                wait_on(h, id, r, next).await;
                let mut watch = h.doc_watch(&key(next)).await?;
                tokio::select! {
                    v=watch.next()=>d=v.context("replacement disappeared")??,
                    _=stopped.notified()=>bail!("ended")
                }
            }
            if pending(&d.value)
                && (d.value["fingerprint"].is_null() || d.value["fingerprint"] == name)
            {
                attached = Some(d.name.clone());
                wait_on(h, id, r, field(&d.value, "id")?).await;
                let mut watch = h.doc_watch(&d.name).await?;
                while pending(&d.value) {
                    tokio::select! {
                        v=watch.next()=>d=v.context("work record disappeared")??,
                        _=stopped.notified()=>bail!("ended")
                    }
                }
                continue;
            }
            if judged(&d.value)
                && d.value["fingerprint"] == name
                && d.value["replaced"].is_null()
                && !plan::is_replacement(r)
                && same_version(&d.value, r)
                && crate::asker::of(&d.value).is_ok()
                && in_force::why(h, &d.value, &Value::Null).await?.is_none()
            {
                let how = if d.value["status"] == "fail" || attached.as_ref() == Some(&d.name) {
                    ReuseKind::Attached
                } else {
                    ReuseKind::Pass
                };
                return Ok(Some((serde_json::from_value(d.value)?, how)));
            }
            h.doc_update(name, claim, current.revision).await
        } else {
            h.doc_create(name, claim).await
        };
        match write {
            Ok(_) => return Ok(None),
            Err(HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}
