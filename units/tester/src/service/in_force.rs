//! Whether the result of a run still counts. The builder writes `replaced` on a build, and
//! `fresh` on a run, at any time, and each result that states that work then counts for
//! nothing (`doc.builder.build.v2`, `doc.tester.run.v2`). The lane refuses such work before
//! a run fetches it. Here it is looked for again before the result is saved and sent.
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

/// Why the result of the run `r` counts for nothing, if it does. `from` is the run whose
/// result it states. The run needed each record at its start, so one that is gone by now
/// says nothing.
pub(super) async fn why(h: &dyn Hub, r: &Value, from: &Value) -> Result<Option<String>> {
    for tested in ["build", "for"] {
        let build = read(h, lane::BUILDS, &r[tested]).await?;
        let maker = read(h, lane::BUILDS, &build["reused"]["from"]).await?;
        if let Some(why) = [&build, &maker].into_iter().find_map(lane::replaced) {
            return Ok(Some(why));
        }
    }
    let leader = read(h, PREFIX, from).await?;
    Ok((!leader["replaced"].is_null()).then(|| "the test run that it reuses is replaced".into()))
}

fn untold(r: &Value) -> bool {
    judged(r) && r["sent_end"] != true
}

/// Take back a saved result that nobody was told yet, if it counts for nothing by now.
/// Once the end was told, readers go by the records, as for any later replacement.
pub(super) async fn recheck(h: &dyn Hub, r: Value) -> Result<Value> {
    if !untold(&r) {
        return Ok(r);
    }
    let Some(why) = why(h, &r, &r["reused"]["from"]).await? else {
        return Ok(r);
    };
    let d = amend(h, field(&r, "id")?, |r| {
        let owed = untold(r);
        if owed {
            not_run(r, &why, None);
            r.as_object_mut().unwrap().remove("reused");
        }
        Ok(owed)
    })
    .await?;
    Ok(d.value)
}
