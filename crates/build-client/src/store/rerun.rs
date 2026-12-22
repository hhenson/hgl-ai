//! A passing build run can answer an earlier failure. Keep the gate key
//! immutable and index the candidate separately, under the same PR cleanup.
use super::*;
use hgl_ai_proto::build::{
    Platform, StepSelection, StepStatus, Trigger, check_build_id, verdict_key, verdict_platform,
};

mod verify;
pub use verify::completion_confirms;

/// Optional platform aliases can exceed the state key limit even when the
/// configured name fits. Storage failures on representable keys still matter.
pub async fn optional_verdict(
    bus: &Bus,
    key: &str,
    head: &str,
    base: &str,
) -> Result<Option<VerdictValue>, StoreError> {
    if hgl_ai_proto::check_state_key(key).is_err() {
        return Ok(None);
    }
    recorded_verdict(bus, key, head, base).await
}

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

/// A gate failure authenticated by its builder's protected completion.
pub struct Failure {
    completion: BuildCompletion,
}

impl Failure {
    pub fn precedes(&self, delivery: u64) -> bool {
        self.completion.delivery < delivery
    }
}

fn links(bytes: &[u8]) -> Vec<String> {
    #[derive(serde::Deserialize)]
    struct Links {
        retries: Vec<String>,
    }
    serde_json::from_slice::<Links>(bytes)
        .map(|links| links.retries)
        .unwrap_or_default()
}

/// A compacted pass is still citable until PR cleanup deletes the index.
pub(super) async fn retained(bus: &Bus, run: &Summary, bytes: &[u8]) -> Result<bool, StoreError> {
    let Some(pr) = run.issue else {
        return Ok(false);
    };
    if run.status != BuildStatus::Pass
        || !run.builder_job
        || check_build_id(&run.id).is_err()
        || hgl_ai_proto::build::check_repo(&run.repo).is_err()
    {
        return Ok(false);
    }
    // A run can link at most the two mac aliases.
    for id in links(bytes).into_iter().take(2) {
        let index = key(&run.repo, pr, &id);
        if check_build_id(&id).is_ok()
            && hgl_ai_proto::check_state_key(&index).is_ok()
            && bus.verdict_get(&index).await?.is_some()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Even a protected verdict can have been copied from the seat-writable
/// legacy mirror. Use its delivery only to locate the builder's evidence.
pub async fn verified_failure(
    bus: &Bus,
    key: &str,
    fail: &VerdictValue,
) -> Result<Option<Failure>, StoreError> {
    if fail.word != VerdictWord::Fail {
        return Ok(None);
    }
    Ok(verified_completion(bus, key, fail)
        .await?
        .map(|completion| Failure { completion }))
}

/// Whether the builder's own completion proves the pass `v` of `key` on the base tree and
/// merged tree it names (hgl-ai#2932). The verdict's text alone is no proof: a legacy row
/// that another account wrote can be mirrored beside the builder's.
pub async fn verified_comparison(
    bus: &Bus,
    key: &str,
    v: &VerdictValue,
) -> Result<bool, StoreError> {
    if v.word != VerdictWord::Pass || v.tree.is_none() || v.base_tree.is_none() {
        return Ok(false);
    }
    let Some(c) = verified_completion(bus, key, v).await? else {
        return Ok(false);
    };
    let recipe = v.recipe.expect("verified completion has a recipe");
    Ok(c.summary.base_tree == v.base_tree
        && (!v.release || release_held(bus, &c.job.repo, recipe, &c.summary).await?))
}

/// The protected completion of the delivery that wrote the judged verdict `v` in `key`.
async fn verified_completion(
    bus: &Bus,
    key: &str,
    v: &VerdictValue,
) -> Result<Option<BuildCompletion>, StoreError> {
    let (true, Some(seq), Some(recipe)) = (v.judged(), v.delivery, v.recipe) else {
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
        && c.job.verdict_key(recipe).as_deref() == Some(key)
        && c.job.verdict.as_deref().and_then(verdict_platform) == Some(s.platform)
        && VerdictWord::of(s.status) == v.word
        && !s.narrowed()
        && Some(&s.id) == v.id.as_ref()
        && Some(&s.host) == v.builder.as_ref()
        && c.job.head == v.head
        && c.job.base.as_ref() == Some(&v.main)
        && s.base_sha == c.job.base
        && s.tree == v.tree
        && s.recipe_rev == v.recipe)
        .then_some(c))
}

/// Both mac aliases can have a failure. A submission preview has no sequence yet.
pub async fn failures(
    bus: &Bus,
    job: &BuildJob,
    platform: Platform,
    recipe: u64,
    seq: Option<u64>,
) -> Result<Vec<Failure>, StoreError> {
    let mut found = Vec::new();
    if !candidate(job) {
        return Ok(found);
    }
    let base = job.base.as_deref().expect("candidate has a base");
    let alias = (platform == Platform::Macos).then_some("mac");
    for name in std::iter::once(platform.as_str()).chain(alias) {
        let key = verdict_key(&job.repo, job.issue, name, &job.head, base, recipe);
        if let Some(v) = optional_verdict(bus, &key, &job.head, base).await?
            && v.recipe == Some(recipe)
            && v.tree.is_some()
            && v.id
                .as_ref()
                .is_some_and(|id| id != &job.id && check_build_id(id).is_ok())
            && let Some(failure) = verified_failure(bus, &key, &v).await?
            && seq.is_none_or(|delivery| failure.precedes(delivery))
        {
            found.push(failure);
        }
    }
    Ok(found)
}

pub fn projection(failed: &[Failure]) -> &[String] {
    failed
        .iter()
        .map(|f| f.completion.job.train_base.as_slice())
        .find(|parts| !parts.is_empty())
        .unwrap_or_default()
}

/// Recheck the same capability at CLI placement, re-offer and sleep recovery.
pub async fn needs_projection(
    bus: &Bus,
    job: &BuildJob,
    platform: Platform,
) -> Result<bool, StoreError> {
    if !candidate(job) {
        return Ok(!job.train_base.is_empty());
    }
    let recipe = match job.recipe_rev {
        Some(rev) => rev,
        None => match recipe_get(bus, &job.repo, None).await? {
            Some(stored) => stored.revision,
            None => return Ok(false),
        },
    };
    let failed = failures(bus, job, platform, recipe, None).await?;
    Ok(!projection(&failed).is_empty())
}

/// Readers verify the winning builder completion in addition to this index.
pub fn key(repo: &str, pr: u64, failed: &str) -> String {
    format!("{}rerun.{failed}", verdict_prefix(repo, pr))
}

// Limit both the serialized value (8 * 22 bytes plus separators) and the
// number of run lookups. The run's reverse link handles older citations.
const MAX_CANDIDATES: usize = 8;

fn candidates(hints: &str) -> impl Iterator<Item = &str> {
    hints
        .split_whitespace()
        .rev()
        .take(MAX_CANDIDATES)
        .filter(|id| check_build_id(id).is_ok())
}

#[test]
fn a_nearly_full_legacy_index_bounds_both_reads_and_the_next_write() {
    let newest = "20261214-123456-000002";
    let hints = format!("{}{newest}", "20261214-123456-000001 ".repeat(45_589));
    assert_eq!(hints.len(), 1_048_569);
    let ids: Vec<_> = candidates(&hints).collect();
    assert_eq!(ids[0], newest);
    assert_eq!(ids.len(), MAX_CANDIDATES);
    assert_eq!(ids.join(" ").len(), 183);
}

/// Fence a pending publication before removing its ID. A competing terminal
/// CAS either loses this revision or wins and makes us repeat selection.
/// An absent run needs the same fence, including any prior delete marker.
async fn fence_pending(bus: &Bus, failure: &Failure, id: &str) -> Result<bool, StoreError> {
    let key = run_key(id);
    let revision = bus.build_revision(&key).await?;
    let result = match bus.build_get(&key).await? {
        Some(entry) => {
            if failure.verified_entry(bus, id, &entry).await?.is_some() {
                return Ok(false);
            }
            bus.build_update_revision(&key, &entry.value, entry.revision)
                .await
                .map(|_| ())
        }
        None => bus.build_del_revision(&key, revision).await,
    };
    match result {
        Ok(()) => Ok(true),
        Err(BusError::Conflict { .. }) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Refresh the index revision even for a replay. A publisher that observed
/// the run after an eviction fence must invalidate the evictor's index CAS.
async fn append(bus: &Bus, key: &str, id: &str, failure: &Failure) -> Result<(), StoreError> {
    let mut attempts_left = 16;
    loop {
        attempts_left -= 1;
        let entry = bus.verdict_get(key).await?;
        let (value, rev) = entry.map(|e| (e.value, e.revision)).unwrap_or_default();
        let mut ids: Vec<_> = candidates(&value).collect();
        ids.reverse();
        if !ids.contains(&id) {
            if ids.len() == MAX_CANDIDATES {
                let winner = Box::pin(failure.winner(bus, &value))
                    .await?
                    .and_then(|(v, _)| v.id);
                // A newer verified pass already preserves the gate and
                // historical citations. Otherwise the victim could become
                // the winner before the index CAS.
                let oldest_won = winner.as_deref() == Some(ids[0]);
                let evict = usize::from(oldest_won);
                if (winner.is_none() || oldest_won)
                    && !Box::pin(fence_pending(bus, failure, ids[evict])).await?
                {
                    // A stale selection also needs the publisher's retry
                    // path if contention outlasts this local retry budget.
                    if attempts_left == 0 {
                        return Err(BusError::Conflict {
                            key: key.to_owned(),
                            expected: rev,
                        }
                        .into());
                    }
                    continue;
                }
                ids.remove(evict);
            }
            ids.push(id);
        }
        match bus.verdict_update(key, &ids.join(" "), rev).await {
            Ok(_) => return Ok(()),
            Err(BusError::Conflict { .. }) if attempts_left > 0 => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

pub(super) async fn eligible(
    bus: &Bus,
    job: &BuildJob,
    run: &Summary,
    seq: u64,
) -> Result<Vec<Failure>, StoreError> {
    let mut eligible = Vec::new();
    if run.status != BuildStatus::Pass || !candidate(job) || run.narrowed() || run.reused.is_some()
    {
        return Ok(eligible);
    }
    let Some(recipe) = run.recipe_rev else {
        return Ok(eligible);
    };
    for fail in failures(bus, job, run.platform, recipe, Some(seq)).await? {
        if let Some(stored) = recipe_get(bus, &job.repo, Some(recipe)).await?
            && covers(&stored.recipe, job, run, &fail)
        {
            eligible.push(fail);
        }
    }
    Ok(eligible)
}

impl Failure {
    pub(super) fn id(&self) -> &str {
        &self.completion.job.id
    }

    pub(super) async fn index(&self, bus: &Bus, job: &BuildJob) -> Result<(), StoreError> {
        append(bus, &key(&job.repo, job.issue, self.id()), &job.id, self).await
    }
}

/// A path or trigger exclusion is legitimate, an unstarted required step is not. A release
/// cut's run is planned as the nightly (hgl-ai#2441): its exclusions are judged against that
/// plan, and only when the run shows the recipe's release steps passed.
pub fn covers(recipe: &Recipe, job: &BuildJob, run: &Summary, failure: &Failure) -> bool {
    let fail = &failure.completion.summary;
    let Ok(plan) = recipe.plan(run.platform, None) else {
        return false;
    };
    let pull_request = crate::selection::job_trigger(job, run.base_sha.clone());
    let release = recipe
        .release
        .as_ref()
        .is_some_and(|r| r.held(recipe, run.platform, &run.steps));
    let plans_as = |trigger: &Trigger| {
        plan.iter()
            .zip(&run.steps)
            .enumerate()
            .all(|(i, (step, result))| {
                step.name == result.name
                    && match result.status {
                        StepStatus::Pass => result.trigger_skip.is_none(),
                        StepStatus::Skipped => {
                            result.trigger_skip.is_some()
                                && result.trigger_skip == step.trigger_skip(trigger)
                                || (step.paths.is_some()
                                    && result.trigger_skip.is_none()
                                    && result.selection == Some(StepSelection::Unrelated)
                                    && fail.steps.get(i).is_some_and(|old| {
                                        old.name == step.name
                                            && old.status == StepStatus::Skipped
                                            && old.selection == Some(StepSelection::Unrelated)
                                    }))
                        }
                        _ => false,
                    }
            })
    };
    candidate(job)
        && run.builder_job
        && !run.dirty
        && !run.worktree
        && run.reused.is_none()
        && run.status == BuildStatus::Pass
        && !run.narrowed()
        && run.platform == fail.platform
        && run.head == fail.head
        && run.base == fail.base
        && run.base_sha == run.base
        && run.tree.is_some()
        && run.tree == fail.tree
        && run.recipe_rev == fail.recipe_rev
        && job.recipe_rev.is_none_or(|r| Some(r) == fail.recipe_rev)
        && !plan.is_empty()
        && run.total_steps == u32::try_from(plan.len()).ok()
        && plan.len() == run.steps.len()
        && (plans_as(&pull_request) || release && plans_as(&Trigger::Nightly))
}
