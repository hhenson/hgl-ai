//! A passing build run can answer an earlier failure. Keep the gate key
//! immutable and index the candidate separately, under the same PR cleanup.
use super::*;
use hgl_ai_proto::build::{Platform, StepSelection, StepStatus, verdict_key};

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

/// The failed gate this ordinary job could retry. Order by the hub's request
/// sequence, never a build ID or a builder's clock.
pub async fn failure(
    bus: &Bus,
    job: &BuildJob,
    platform: Platform,
    recipe: u64,
    seq: u64,
) -> Result<Option<VerdictValue>, StoreError> {
    if !candidate(job) {
        return Ok(None);
    }
    let base = job.base.as_deref().expect("candidate has a base");
    let alias = (platform == Platform::Macos).then_some("mac");
    for name in std::iter::once(platform.as_str()).chain(alias) {
        let key = verdict_key(&job.repo, job.issue, name, &job.head, base, recipe);
        if let Some(v) = recorded_verdict(bus, &key, &job.head, base).await?
            && v.word == VerdictWord::Fail
            && v.recipe == Some(recipe)
            && v.tree.is_some()
            && v.id.as_ref().is_some_and(|id| id != &job.id)
            && v.delivery.is_some_and(|old| old < seq)
        {
            return Ok(Some(v));
        }
    }
    Ok(None)
}

/// The ID is only a hint. Readers verify the winning builder completion.
pub fn key(repo: &str, pr: u64, failed: &str) -> String {
    format!("{}rerun.{failed}", verdict_prefix(repo, pr))
}

pub(super) async fn index(
    bus: &Bus,
    job: &BuildJob,
    run: &Summary,
    seq: u64,
) -> Result<(), StoreError> {
    if run.status != BuildStatus::Pass || !candidate(job) || run.narrowed() || run.reused.is_some()
    {
        return Ok(());
    }
    let Some(recipe) = run.recipe_rev else {
        return Ok(());
    };
    if let Some(fail) = failure(bus, job, run.platform, recipe, seq).await?
        && let Some(id) = &fail.id
        && hgl_ai_proto::build::check_build_id(id).is_ok()
        && let Some(stored) = recipe_get(bus, &job.repo, Some(recipe)).await?
        && covers(&stored.recipe, job, run, &fail)
    {
        bus.verdict_put(&key(&job.repo, job.issue, id), &job.id)
            .await?;
    }
    Ok(())
}

/// A path or trigger exclusion is legitimate, an unstarted required step is not.
pub fn covers(recipe: &Recipe, job: &BuildJob, run: &Summary, fail: &VerdictValue) -> bool {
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
        && plan.iter().zip(&run.steps).all(|(step, result)| {
            step.name == result.name
                && match result.status {
                    StepStatus::Pass => result.trigger_skip.is_none(),
                    StepStatus::Skipped => {
                        result.trigger_skip.is_some()
                            && result.trigger_skip == step.trigger_skip(&trigger)
                            || (step.paths.is_some()
                                && result.trigger_skip.is_none()
                                && result.selection == Some(StepSelection::Unrelated))
                    }
                    _ => false,
                }
        })
}
