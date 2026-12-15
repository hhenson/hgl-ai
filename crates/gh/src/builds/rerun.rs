//! Resolve failed gates without mutating the original builder verdict.
use super::*;
use hgl_ai_proto::build::{
    BuildCompletion, RunRecord, check_build_id, completion_delivery_key, completion_digest, run_key,
};

/// Non-gate jobs need no verdict. Follow the winning run's provenance to
/// the exact builder-written bytes and reject displaced deliveries.
pub(crate) async fn completion_confirms(
    bus: &Bus,
    record: &RunRecord,
    revision: u64,
) -> Result<std::result::Result<BuildJob, String>> {
    let Some(proof) = &record.completion else {
        return Ok(Err("no completion proof".into()));
    };
    if record.handoff.is_some() {
        return Ok(Err("run record has a pending handoff".into()));
    }
    if proof.completion_rev == 0 {
        return Ok(Err("completion_rev is 0".into()));
    }
    if proof.completion_rev >= revision {
        return Ok(Err(format!(
            "completion_rev {} is not below run revision {revision}",
            proof.completion_rev
        )));
    }
    let key = completion_delivery_key(proof.delivery);
    let Some(entry) = bus.build_get_revision(&key, proof.completion_rev).await? else {
        return Ok(Err(format!(
            "missing completion proof at {key} rev {}",
            proof.completion_rev
        )));
    };
    if completion_digest(&entry.value) != proof.digest {
        return Ok(Err("completion digest mismatch".into()));
    }
    let Ok(completion) = serde_json::from_slice::<BuildCompletion>(&entry.value) else {
        return Ok(Err("invalid completion record JSON".into()));
    };
    // A gate job can finish successfully after losing the verdict write.
    // Only the recorded verdict can confirm such a job.
    if completion.job.verdict.is_some() {
        return Ok(Err("completion carries a job verdict".into()));
    }
    if let Err(why) = completion.check() {
        return Ok(Err(format!("invalid completion record: {why}")));
    }
    if completion.delivery != proof.delivery {
        return Ok(Err("completion delivery mismatch".into()));
    }
    if completion.summary != record.summary {
        return Ok(Err("completion summary differs from run record".into()));
    }
    let run = &completion.summary;
    if let Some(movement) = bus.build_movement(&run.id).await?
        && !movement.owns_delivery(&completion.job, &run.host, completion.delivery)
    {
        return Ok(Err("movement does not own delivery".into()));
    }
    let current = bus.build_revision(&run_key(&run.id)).await?;
    if current != revision {
        return Ok(Err(format!(
            "run record revised after completion proof ({revision} -> {current})"
        )));
    }
    Ok(Ok(completion.job))
}

pub(crate) struct Replacement {
    pub failed: String,
    pub pass: VerdictValue,
    pub revision: u64,
}

impl Replacement {
    pub fn confirms(&self, id: &str, revision: u64) -> bool {
        self.pass.id.as_deref() == Some(id) && self.revision == revision
    }
}

pub(super) async fn replacement(
    bus: &Bus,
    w: &Want<'_>,
    fail: &VerdictValue,
) -> Result<Option<Replacement>> {
    Ok(replacements(bus, w, fail, false).await?.pop())
}

/// Trust neither the index by itself nor a seat-writable run summary.
/// The gate stops at the first verified pass. Land accepts any verified citation.
async fn replacements(
    bus: &Bus,
    w: &Want<'_>,
    fail: &VerdictValue,
    all: bool,
) -> Result<Vec<Replacement>> {
    let mut confirmed = Vec::new();
    let (VerdictWord::Fail, Some(id), Some(_)) = (fail.word, &fail.id, fail.delivery) else {
        return Ok(confirmed);
    };
    if check_build_id(id).is_err()
        || fail.tree.is_none()
        || fail.recipe != Some(w.recipe)
        || !fail.is_for(w.head, w.main)
    {
        return Ok(confirmed);
    }
    let Some(hint) = bus
        .verdict_get(&store::rerun::key(w.repo, w.pr, id))
        .await?
    else {
        return Ok(confirmed);
    };
    let Some(failure) = store::rerun::verified_failure(bus, &w.key(), fail)
        .await
        .map_err(store_err)?
    else {
        return Ok(confirmed);
    };
    for candidate in hint.value.split_whitespace().rev() {
        if check_build_id(candidate).is_ok()
            && candidate != id
            && let Some(pass) = Box::pin(verify(bus, w, &failure, id, candidate)).await?
        {
            confirmed.push(pass);
            if !all {
                break;
            }
        }
    }
    Ok(confirmed)
}

async fn verify(
    bus: &Bus,
    w: &Want<'_>,
    failure: &store::rerun::Failure,
    id: &str,
    candidate: &str,
) -> Result<Option<Replacement>> {
    let Some(entry) = bus.build_get(&run_key(candidate)).await? else {
        return Ok(None);
    };
    let Ok(record) = serde_json::from_slice::<RunRecord>(&entry.value) else {
        return Ok(None);
    };
    let run = &record.summary;
    if run.id != candidate
        || run.repo != w.repo
        || run.issue != Some(w.pr)
        || verdict_platform(w.name) != Some(run.platform)
    {
        return Ok(None);
    }
    let Some(proof) = record.completion.as_ref() else {
        return Ok(None);
    };
    let Ok(job) = Box::pin(completion_confirms(bus, &record, entry.revision)).await? else {
        return Ok(None);
    };
    if job.issue != w.pr || !failure.precedes(proof.delivery) {
        return Ok(None);
    }
    let Some(recipe) = store::recipe_get(bus, w.repo, Some(w.recipe))
        .await
        .map_err(store_err)?
    else {
        return Ok(None);
    };
    if !store::rerun::covers(&recipe.recipe, &job, run, failure) {
        return Ok(None);
    }
    let Some(mut pass) = VerdictValue::of(run) else {
        return Ok(None);
    };
    pass.delivery = Some(proof.delivery);
    pass.reason = Some(format!(
        "supersedes {id}{}",
        pass.reason.map(|r| format!(", {r}")).unwrap_or_default()
    ));
    Ok(Some(Replacement {
        failed: id.into(),
        pass,
        revision: entry.revision,
    }))
}

pub(crate) type Failures = BTreeMap<String, Vec<Replacement>>;

/// An exact failure takes precedence over citations of other scopes or pairs.
pub(crate) async fn failures(
    bus: &Bus,
    repo: &str,
    pr: u64,
    head: &str,
    main: &str,
    tree: &str,
    names: &[String],
) -> Result<Failures> {
    let mut found = BTreeMap::new();
    let Some(recipe) = store::recipe_get(bus, repo, None)
        .await
        .map_err(store_err)?
    else {
        return Ok(found);
    };
    for name in names {
        let w = Want {
            forge: None,
            repo,
            pr,
            head,
            main,
            name,
            recipe: recipe.revision,
        };
        let mut value = store::recorded_verdict(bus, &w.key(), head, main)
            .await
            .map_err(store_err)?;
        let dispatch;
        let mut source = w;
        if !value.as_ref().is_some_and(VerdictValue::judged)
            && let Some(platform) = verdict_platform(name)
        {
            // Land has already computed this merge tree. Apply the gate's
            // same-tree reuse rule before consulting another PR's dispatch.
            let candidates = Box::pin(tree_verdicts(bus, &source, false)).await?;
            if reuse(&candidates, tree).is_some() {
                continue;
            }
            let (entry, _) = dispatch_for(bus, &source, &source.pair(platform)).await?;
            let cutoff =
                chrono::Utc::now().timestamp() - hgl_ai_bus::NOTES_MAX_AGE.as_secs() as i64;
            dispatch = entry
                .filter(|(d, e)| source.matches(&d.asked) && (d.exhausted || e.created > cutoff))
                .map(|(d, _)| d);
            let origin = dispatch_origin(&source, dispatch.as_ref())?;
            if origin.pr != pr || origin.name != name {
                value = store::recorded_verdict(bus, &origin.key(), head, main)
                    .await
                    .map_err(store_err)?;
                source = origin;
            }
        }
        if let Some(fail) = value.filter(|v| v.word == VerdictWord::Fail) {
            let pass = Box::pin(replacements(bus, &source, &fail, true)).await?;
            found.insert(name.clone(), pass);
        }
    }
    Ok(found)
}
