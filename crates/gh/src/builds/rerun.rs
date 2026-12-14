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

/// Trust neither the index by itself nor a seat-writable run summary.
pub(super) async fn replacement(
    bus: &Bus,
    w: &Want<'_>,
    fail: &VerdictValue,
) -> Result<Option<Replacement>> {
    let (VerdictWord::Fail, Some(id), Some(seq)) = (fail.word, &fail.id, fail.delivery) else {
        return Ok(None);
    };
    if check_build_id(id).is_err()
        || fail.tree.is_none()
        || fail.recipe != Some(w.recipe)
        || !fail.is_for(w.head, w.main)
    {
        return Ok(None);
    }
    let Some(hint) = bus
        .verdict_get(&store::rerun::key(w.repo, w.pr, id))
        .await?
    else {
        return Ok(None);
    };
    if check_build_id(&hint.value).is_err() || hint.value == *id {
        return Ok(None);
    }
    let Some(entry) = bus.build_get(&run_key(&hint.value)).await? else {
        return Ok(None);
    };
    let Ok(record) = serde_json::from_slice::<RunRecord>(&entry.value) else {
        return Ok(None);
    };
    let run = &record.summary;
    if run.id != hint.value
        || run.repo != w.repo
        || run.issue != Some(w.pr)
        || verdict_platform(w.name) != Some(run.platform)
    {
        return Ok(None);
    }
    let Some(proof) = record.completion.as_ref().filter(|p| p.delivery > seq) else {
        return Ok(None);
    };
    let Ok(job) = Box::pin(completion_confirms(bus, &record, entry.revision)).await? else {
        return Ok(None);
    };
    let Some(recipe) = store::recipe_get(bus, w.repo, Some(w.recipe))
        .await
        .map_err(store_err)?
    else {
        return Ok(None);
    };
    if job.issue != w.pr || !store::rerun::covers(&recipe.recipe, &job, run, fail) {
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
        failed: id.clone(),
        pass,
        revision: entry.revision,
    }))
}

pub(crate) type Failures = BTreeMap<String, Option<Replacement>>;

/// An exact failure takes precedence over citations of other scopes or pairs.
pub(crate) async fn failures(
    bus: &Bus,
    repo: &str,
    pr: u64,
    head: &str,
    main: &str,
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
            repo,
            pr,
            head,
            main,
            name,
            recipe: recipe.revision,
        };
        let (_, value) = Box::pin(read_recorded(bus, &w.key(), &w)).await?;
        if let Some(fail) = value.filter(|v| v.word == VerdictWord::Fail && v.is_for(head, main)) {
            let pass = Box::pin(replacement(bus, &w, &fail)).await?;
            found.insert(name.clone(), pass);
        }
    }
    Ok(found)
}
