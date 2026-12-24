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
    let leader = read(h, PREFIX, from).await?;
    if !leader["replaced"].is_null() {
        return Ok(Some("the test run that it reuses is replaced".into()));
    }
    tested(h, &leader).await
}

/// Whether to say no more of the saved result `r`, as its work, or the run itself, is
/// replaced by now. The run that replaces it answers its asker. The outcome stays as it was saved: its end can be told already, also where the answer to
/// that was lost, and another one would contradict it. The record says why no more came.
pub(super) async fn withheld(h: &dyn Hub, r: &Value) -> Result<bool> {
    let id = field(r, "id")?;
    let mut why = why(h, r, &r["reused"]["from"]).await?;
    if why.is_none() {
        // Read last and anew: `fresh` can have written it since `r` was read.
        let own = get(h, id).await?.value;
        why = (!own["replaced"].is_null()).then(|| "the test run is replaced".into());
    }
    let Some(why) = why else {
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
