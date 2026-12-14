//! A passing build run can answer an earlier failure. Keep the gate key
//! immutable and index the candidate separately, under the same PR cleanup.
use super::*;
use hgl_ai_proto::build::{
    Platform, StepSelection, StepStatus, check_build_id, verdict_key, verdict_platform,
};

fn candidate(job: &BuildJob) -> bool {
    job.verdict.is_none()
        && !job.worktree
        && job.worktree_trigger.is_none()
        && job.steps.is_none()
        && job.issue != 0
        && job
            .base
            .as_deref()
            .is_some_and(|b| hgl_ai_proto::check_head(b).is_ok())
}

/// Handoffs change the delivery, never the age of the frozen request.
/// A legacy movement without the original sequence cannot prove order.
async fn original(bus: &Bus, id: &str, delivery: u64) -> Result<Option<u64>, StoreError> {
    Ok(match bus.build_movement(id).await? {
        None => Some(delivery),
        Some(m) => m
            .original
            .filter(|n| *n > 0 && *n <= m.through && m.through < delivery),
    })
}

/// Retain both cited rows until PR cleanup deletes the protected index.
pub(super) async fn retained(bus: &Bus, run: &Summary, bytes: &[u8]) -> Result<bool, StoreError> {
    #[derive(serde::Deserialize)]
    struct Links {
        retries: Option<Vec<String>>,
    }
    let Some(pr) = run.issue else {
        return Ok(false);
    };
    if !run.builder_job
        || check_build_id(&run.id).is_err()
        || hgl_ai_proto::build::check_repo(&run.repo).is_err()
    {
        return Ok(false);
    }
    if run.status == BuildStatus::Fail {
        return Ok(bus
            .verdict_get(&key(&run.repo, pr, &run.id))
            .await?
            .is_some());
    }
    if let Ok(Links { retries: Some(ids) }) = serde_json::from_slice(bytes) {
        for id in ids {
            if check_build_id(&id).is_ok()
                && let Some(e) = bus.verdict_get(&key(&run.repo, pr, &id)).await?
                && e.value.split_whitespace().any(|s| s == run.id)
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub async fn later(
    bus: &Bus,
    job: &BuildJob,
    delivery: u64,
    fail: &VerdictValue,
) -> Result<bool, StoreError> {
    let (Some(id), Some(seq)) = (&fail.id, fail.delivery) else {
        return Ok(false);
    };
    let Some(first) = original(bus, id, seq).await? else {
        return Ok(false);
    };
    Ok(original(bus, &job.id, delivery)
        .await?
        .is_some_and(|n| n > first))
}

/// Read the builder's original plan and projection, never the mutable run row.
pub async fn gate_completion(
    bus: &Bus,
    job: &BuildJob,
    platform: Platform,
    fail: &VerdictValue,
) -> Result<Option<BuildCompletion>, StoreError> {
    let Some(seq) = fail.delivery else {
        return Ok(None);
    };
    let Some(entry) = bus.build_get(&completion_delivery_key(seq)).await? else {
        return Ok(None);
    };
    let Ok(c) = serde_json::from_slice::<BuildCompletion>(&entry.value) else {
        return Ok(None);
    };
    let s = &c.summary;
    Ok((c.check().is_ok()
        && c.delivery == seq
        && c.job.verdict.as_deref().and_then(verdict_platform) == Some(platform)
        && c.job.issue == job.issue
        && c.job.repo == job.repo
        && s.status == BuildStatus::Fail
        && s.platform == platform
        && Some(&s.id) == fail.id.as_ref()
        && Some(&s.host) == fail.builder.as_ref()
        && c.job.head == fail.head
        && c.job.base.as_ref() == Some(&fail.main)
        && s.tree == fail.tree
        && s.recipe_rev == fail.recipe)
        .then_some(c))
}

/// Both mac aliases can have a failure. A submission preview has no sequence yet.
pub async fn failures(
    bus: &Bus,
    job: &BuildJob,
    platform: Platform,
    recipe: u64,
    seq: Option<u64>,
) -> Result<Vec<VerdictValue>, StoreError> {
    let mut found = Vec::new();
    if !candidate(job) {
        return Ok(found);
    }
    let base = job.base.as_deref().expect("candidate has a base");
    let alias = (platform == Platform::Macos).then_some("mac");
    for name in std::iter::once(platform.as_str()).chain(alias) {
        let key = verdict_key(&job.repo, job.issue, name, &job.head, base, recipe);
        if let Some(v) = recorded_verdict(bus, &key, &job.head, base).await?
            && v.word == VerdictWord::Fail
            && v.recipe == Some(recipe)
            && v.tree.is_some()
            && v.id
                .as_ref()
                .is_some_and(|id| id != &job.id && check_build_id(id).is_ok())
            && v.delivery.is_some()
        {
            if let Some(seq) = seq
                && !later(bus, job, seq, &v).await?
            {
                continue;
            }
            found.push(v);
        }
    }
    Ok(found)
}

pub async fn projection(
    bus: &Bus,
    job: &BuildJob,
    platform: Platform,
    failed: &[VerdictValue],
) -> Result<Vec<String>, StoreError> {
    for fail in failed {
        if let Some(c) = gate_completion(bus, job, platform, fail).await?
            && !c.job.train_base.is_empty()
        {
            return Ok(c.job.train_base);
        }
    }
    Ok(Vec::new())
}

/// The ID is only a hint. Readers verify the winning builder completion.
pub fn key(repo: &str, pr: u64, failed: &str) -> String {
    format!("{}rerun.{failed}", verdict_prefix(repo, pr))
}

/// Append before the run CAS. A stalled publisher cannot hide an older winner.
async fn append(bus: &Bus, key: &str, id: &str) -> Result<(), StoreError> {
    for _ in 0..16 {
        let entry = bus.verdict_get(key).await?;
        let (mut ids, rev) = entry.map(|e| (e.value, e.revision)).unwrap_or_default();
        if ids.split_whitespace().any(|s| s == id) {
            return Ok(());
        }
        if !ids.is_empty() {
            ids.push(' ');
        }
        ids.push_str(id);
        match bus.verdict_update(key, &ids, rev).await {
            Ok(_) => return Ok(()),
            Err(BusError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(StoreError::Other("rerun index changed repeatedly".into()))
}

pub(super) async fn index(
    bus: &Bus,
    job: &BuildJob,
    run: &Summary,
    seq: u64,
) -> Result<Vec<String>, StoreError> {
    let mut indexed = Vec::new();
    if run.status != BuildStatus::Pass || !candidate(job) || run.narrowed() || run.reused.is_some()
    {
        return Ok(indexed);
    }
    let Some(recipe) = run.recipe_rev else {
        return Ok(indexed);
    };
    for fail in failures(bus, job, run.platform, recipe, Some(seq)).await? {
        let original = gate_completion(bus, job, run.platform, &fail).await?;
        if let Some(id) = &fail.id
            && let Some(stored) = recipe_get(bus, &job.repo, Some(recipe)).await?
            && covers(&stored.recipe, job, run, &fail, original.as_ref())
        {
            append(bus, &key(&job.repo, job.issue, id), &job.id).await?;
            indexed.push(id.clone());
        }
    }
    Ok(indexed)
}

/// A path or trigger exclusion is legitimate, an unstarted required step is not.
pub fn covers(
    recipe: &Recipe,
    job: &BuildJob,
    run: &Summary,
    fail: &VerdictValue,
    original: Option<&BuildCompletion>,
) -> bool {
    let Ok(plan) = recipe.plan(run.platform, None) else {
        return false;
    };
    let trigger = crate::selection::job_trigger(job, run.base_sha.clone());
    candidate(job)
        && run.builder_job
        && !run.dirty
        && !run.worktree
        && run.reused.is_none()
        && run.status == BuildStatus::Pass
        && !run.narrowed()
        && run.head.as_ref() == Some(&fail.head)
        && run.base.as_ref() == Some(&fail.main)
        && run.base_sha == run.base
        && run.tree.is_some()
        && run.tree == fail.tree
        && run.recipe_rev == fail.recipe
        && job.recipe_rev.is_none_or(|r| Some(r) == fail.recipe)
        && !plan.is_empty()
        && run.total_steps == u32::try_from(plan.len()).ok()
        && plan.len() == run.steps.len()
        && plan
            .iter()
            .zip(&run.steps)
            .enumerate()
            .all(|(i, (step, result))| {
                step.name == result.name
                    && match result.status {
                        StepStatus::Pass => result.trigger_skip.is_none(),
                        StepStatus::Skipped => {
                            result.trigger_skip.is_some()
                                && result.trigger_skip == step.trigger_skip(&trigger)
                                || (step.paths.is_some()
                                    && result.trigger_skip.is_none()
                                    && result.selection == Some(StepSelection::Unrelated)
                                    && original.and_then(|c| c.summary.steps.get(i)).is_some_and(
                                        |old| {
                                            old.name == step.name
                                                && old.status == StepStatus::Skipped
                                                && old.selection == Some(StepSelection::Unrelated)
                                        },
                                    ))
                        }
                        _ => false,
                    }
            })
}
