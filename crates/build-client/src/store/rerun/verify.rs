//! The gate, Land citations and index compaction all select the same verified pass.
use super::*;

/// Non-gate jobs need no verdict. Follow the winning run's provenance to
/// the exact builder-written bytes and reject displaced deliveries.
pub async fn completion_confirms(
    bus: &Bus,
    record: &RunRecord,
    revision: u64,
) -> Result<Result<BuildJob, String>, StoreError> {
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

impl Failure {
    /// Return the most recent indexed candidate with a committed, verified run.
    pub async fn winner(
        &self,
        bus: &Bus,
        hints: &str,
    ) -> Result<Option<(VerdictValue, u64)>, StoreError> {
        for id in candidates(hints) {
            let Some(entry) = bus.build_get(&run_key(id)).await? else {
                continue;
            };
            if let Some(pass) = self.verified_entry(bus, id, &entry).await? {
                return Ok(Some((pass, entry.revision)));
            }
        }
        Ok(None)
    }

    pub(super) async fn verified_entry(
        &self,
        bus: &Bus,
        id: &str,
        entry: &hgl_ai_bus::BuildEntry,
    ) -> Result<Option<VerdictValue>, StoreError> {
        let Ok(record) = serde_json::from_slice::<RunRecord>(&entry.value) else {
            return Ok(None);
        };
        if record.summary.id != id {
            return Ok(None);
        }
        self.verify(bus, &record, entry.revision).await
    }

    /// A run's reverse link is only a hint. Recheck the cited run itself
    /// against both protected completions even after it leaves the index.
    pub async fn confirms_citation(
        &self,
        bus: &Bus,
        record: &RunRecord,
        entry: &hgl_ai_bus::BuildEntry,
    ) -> Result<bool, StoreError> {
        Ok(links(&entry.value).contains(&self.completion.job.id)
            && self.verify(bus, record, entry.revision).await?.is_some())
    }

    async fn verify(
        &self,
        bus: &Bus,
        record: &RunRecord,
        revision: u64,
    ) -> Result<Option<VerdictValue>, StoreError> {
        let gate = &self.completion.job;
        let run = &record.summary;
        if run.id == gate.id
            || run.repo != gate.repo
            || run.issue != Some(gate.issue)
            || run.platform != self.completion.summary.platform
        {
            return Ok(None);
        }
        let Some(proof) = record.completion.as_ref() else {
            return Ok(None);
        };
        if !self.precedes(proof.delivery) {
            return Ok(None);
        }
        let Ok(job) = completion_confirms(bus, record, revision).await? else {
            return Ok(None);
        };
        if job.issue != gate.issue {
            return Ok(None);
        }
        let Some(recipe) = recipe_get(bus, &gate.repo, self.completion.summary.recipe_rev).await?
        else {
            return Ok(None);
        };
        if !covers(&recipe.recipe, &job, run, self) {
            return Ok(None);
        }
        let Some(mut pass) = VerdictValue::of(run) else {
            return Ok(None);
        };
        pass.delivery = Some(proof.delivery);
        pass.release = pass.judged()
            && recipe
                .recipe
                .release
                .as_ref()
                .is_some_and(|r| r.held(&recipe.recipe, run.platform, &run.steps));
        pass.reason = Some(format!(
            "supersedes {}{}",
            gate.id,
            pass.reason.map(|r| format!(", {r}")).unwrap_or_default()
        ));
        Ok(Some(pass))
    }
}
