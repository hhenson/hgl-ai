//! One claim of an ID for everyone who makes a build. An ID that is promised before its build
//! has a record is kept in a note, which is first only wanted. The one that wants it looks
//! for a record and a claim of the lander's artifacts, and only then holds it. Every other
//! build looks for that note once its own record or claim is there. A wanted note gives way
//! to it, and it gives way to a held one. So of two exactly one gets the ID, also where one
//! of them stopped between its steps.
use super::*;

const RESERVED: &str = "doc.builder.reserved.";

fn note(id: &str) -> String {
    format!("{RESERVED}{id}")
}

/// What tells the build `r` from every other that could get its ID.
pub(super) fn identity(r: &Value) -> Value {
    let asked = &r["asked"];
    let ask = match asked["request"].is_object() {
        true => &asked["request"]["env"]["id"],
        false => &asked["event"]["id"],
    };
    json!({"replaces":r["replaces"],"again_of":r["again_of"],"ask":ask})
}

/// Take `id` for the build that will be `holder`, as [`identity`] has it. False: another
/// build has it or wants it.
pub(super) async fn hold(h: &dyn Hub, id: &str, holder: &Value) -> Result<bool> {
    let name = note(id);
    loop {
        let wanted = match h.doc_get(&name).await? {
            Some(d) if d.value["for"] != *holder => return Ok(false),
            Some(d) if d.value["held"] == true => return Ok(true),
            Some(d) => d.revision,
            None => match h
                .doc_create(&name, json!({"for":holder,"held":false}))
                .await
            {
                Ok(revision) => revision,
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            },
        };
        let free = h.doc_get(&key(id)).await?.is_none()
            && h.doc_get(&landing::claim_doc(id)).await?.is_none();
        let settled = match free {
            true => {
                let held = json!({"for":holder,"held":true});
                h.doc_update(&name, held, wanted).await.map(drop)
            }
            false => h.doc_delete(&name, wanted).await,
        };
        match settled {
            Ok(()) => return Ok(free),
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

/// Whether `id` is taken for the build `holder`.
pub(super) async fn is_held_for(h: &dyn Hub, id: &str, holder: &Value) -> Result<bool> {
    let kept = h.doc_get(&note(id)).await?;
    Ok(kept.is_some_and(|d| d.value["for"] == *holder && d.value["held"] == true))
}

/// Whether the build `r`, whose record or claim is there, keeps its ID.
pub(super) async fn keeps(h: &dyn Hub, r: &Value) -> Result<bool> {
    let (name, own) = (note(field(r, "id")?), identity(r));
    while let Some(d) = h.doc_get(&name).await? {
        if d.value["for"] == own {
            return Ok(true);
        }
        if d.value["held"] == true {
            return Ok(false);
        }
        match h.doc_delete(&name, d.revision).await {
            Ok(()) => return Ok(true),
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(true)
}

/// Whether another build has the ID of `r`, or it is held for one. `r` has `id` and `asked`.
pub(super) async fn is_taken(h: &dyn Hub, r: &Value) -> Result<bool> {
    let id = field(r, "id")?;
    let record = h.doc_get(&key(id)).await?;
    let kept = h.doc_get(&note(id)).await?;
    Ok(record.is_some_and(|d| d.value["asked"] != r["asked"])
        || kept.is_some_and(|d| d.value["held"] == true && d.value["for"] != identity(r)))
}

/// Whether a build that is still to be made should not begin with `id`.
pub(super) async fn is_kept(h: &dyn Hub, id: &str) -> Result<bool> {
    Ok(h.doc_get(&note(id)).await?.is_some())
}

/// It has not begun, and nobody was told of it.
fn is_new(r: &Value) -> bool {
    r["status"] == "queued" || r["status"] == "not-run" && r["published"] != true
}

/// Take back the record of `r`, whose ID is held for another build. It has not started, and
/// its end was not told: each needs [`keeps`] before.
pub(super) async fn withdraw(h: &dyn Hub, r: &Value) -> Result<()> {
    let name = key(field(r, "id")?);
    while let Some(d) = h.doc_get(&name).await?
        && identity(&d.value) == identity(r)
        && d.value["asked"] == r["asked"]
        && is_new(&d.value)
    {
        match h.doc_delete(&name, d.revision).await {
            Ok(()) => break,
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// The build under `id`, which is held for `holder`. The record of any other build goes: the
/// one who wrote it stopped before it could look.
pub(super) async fn held_build(h: &dyn Hub, id: &str, holder: &Value) -> Result<Option<Value>> {
    let Some(d) = h.doc_get(&key(id)).await? else {
        return Ok(None);
    };
    if identity(&d.value) == *holder {
        return Ok(Some(d.value));
    }
    ensure!(is_new(&d.value), "an unrelated build has the ID {id}");
    h.doc_delete(&d.name, d.revision).await?;
    Ok(None)
}
