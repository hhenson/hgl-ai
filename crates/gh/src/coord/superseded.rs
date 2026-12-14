//! An implementor's pushed build has a task number for receipt routing and
//! no gate dispatch. Match it to the open PR on the registered task branch.
use hgl_ai_build_client::{request, store, summary};
use hgl_ai_bus::Bus;
use hgl_ai_proto::build::{BuildJob, BuildStatus, Summary, run_key};
use hgl_ai_proto::{TreeRecord, check_head};

use crate::{Result, Settings, forge::Forge, guard::Guard, state, store_err, table::PrInfo};

fn replaced<'a>(job: &BuildJob, trees: &[TreeRecord], pulls: &'a [PrInfo]) -> Option<&'a PrInfo> {
    if job.measurement || job.worktree || job.verdict.is_some() || job.steps.is_some() {
        return None;
    }
    let tree = state::current_implementor(trees, &job.repo, job.issue)?;
    if job.notify.as_ref() != Some(&tree.seat) || job.requester != tree.seat.as_str() {
        return None;
    }
    let branch = tree.branch.as_deref()?;
    let mut matches = pulls
        .iter()
        .filter(|p| !p.cross_repository && p.row.repo == job.repo && p.branch == branch);
    let pull = matches.next()?;
    (matches.next().is_none() && check_head(&pull.row.head).is_ok() && pull.row.head != job.head)
        .then_some(pull)
}

/// Check the delivery and run again on a concurrent claim. A handoff to
/// another lane is left to a fresh look at that lane's delivery.
fn matches_run(job: &BuildJob, label: &str, run: &Summary) -> bool {
    run.builder_job
        && !run.worktree
        && run.host == label
        && run.repo == job.repo
        && run.issue == Some(job.issue)
        && run.head.as_ref() == Some(&job.head)
        && run.base == job.base
        && run.requester.as_ref() == Some(&job.requester)
}

/// Use the round only for discovery. A new push may already have restored
/// the old head, or the job may be newer than the round itself.
pub(crate) async fn tasks<F: Forge>(
    forge_for: impl Fn(&str) -> Result<F>,
    s: &Settings,
    bus: &Bus,
    pulls: &[PrInfo],
) -> Result<()> {
    if pulls.is_empty() {
        return Ok(());
    }
    let trees = bus.trees().await?;
    for b in bus.builders().await? {
        for (seq, job, stamp) in bus.builder_inbox_jobs(&b.inbox, true).await? {
            let Some(pull) = replaced(&job, &trees, pulls) else {
                continue;
            };
            let run = store::run_get(bus, &job.id).await.map_err(store_err)?;
            if run.as_ref().is_some_and(|r| {
                !matches!(r.status, BuildStatus::Queued | BuildStatus::Running)
                    || store::cancelling(r)
                    || !matches_run(&job, &b.label, r)
            }) || run.is_none() && bus.build_revision(&run_key(&job.id)).await? != 0
                || !request::owns_delivery(bus, &job, &b.label, seq)
                    .await
                    .map_err(store_err)?
            {
                continue;
            }
            Guard::new(Some(bus), None)
                .check_hold("check superseded task build")
                .await?;
            let forge = forge_for(&job.repo)?;
            let current = match forge.fetch_pr(&job.repo, pull.row.number).await {
                Ok(p) => p,
                Err(e @ crate::Error::RateLimited(_)) => return Err(e),
                Err(e) => {
                    tracing::info!(id = %job.id, "cannot confirm task PR head: {e}");
                    continue;
                }
            };
            if current.merged
                || current.state != "open"
                || current.head != pull.row.head
                || current.branch != pull.branch
                || !current.head_is_on(&s.full(&job.repo))
            {
                continue;
            }
            if run.is_none() {
                // A full lane may not have taken this delivery yet. Never
                // resurrect a trimmed run. On a concurrent claim use the
                // ordinary cancellation path below.
                let mut queued = request::queued(&job, &b);
                queued.started_at = stamp;
                queued.recipe_rev = job.recipe_rev;
                let stopped = summary::not_run(queued, store::CANCELLED);
                match store::run_update_revision(bus, &stopped, 0).await {
                    Ok(_) => continue,
                    Err(store::StoreError::Bus(hgl_ai_bus::BusError::Conflict { .. })) => {}
                    Err(e) => return Err(store_err(e)),
                }
            }
            let reason = format!("superseded by a Ready at {}", &current.head[..12]);
            if let Err(e) = store::cancel(bus, &job.id, Some(&reason), |run| {
                matches_run(&job, &b.label, run)
            })
            .await
            {
                tracing::info!(id = %job.id, "superseded task build not cancelled: {e}");
            }
        }
    }
    Ok(())
}
