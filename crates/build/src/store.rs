//! Local result files and execution cancellation extend the hub client.
use hgl_ai_bus::Bus;
use hgl_ai_proto::build::{BuildJob, BuildStatus, StepStatus, Summary};
use std::path::Path;

pub use hgl_ai_build_client::store::*;

pub const STATUS_FILE: &str = "status.json";
pub const SUMMARY_FILE: &str = "summary.json";
/// Wait for the execution to unwind after signalling it. Dropping a
/// spawn_blocking handle would leave the process tree and its slot live.
pub async fn cancellable<T>(
    bus: &Bus,
    id: &str,
    stop: &crate::exec::Cancel,
    renew: &tokio::sync::mpsc::Sender<tokio::sync::oneshot::Sender<()>>,
    execution: impl Future<Output = T>,
) -> (T, Option<String>) {
    tokio::pin!(execution);
    // Ask the job's keepalive for an early renewal on a broken subscription.
    // The first event includes the latest value.
    let requested = async {
        loop {
            match bus.wait_run(id, cancelling).await {
                Ok(s) => break stop_reason(&s).map(str::to_owned),
                Err(e) => {
                    tracing::warn!(id, "watching cancellation: {e}");
                    let (resume, ready) = tokio::sync::oneshot::channel();
                    if renew.send(resume).await.is_err() || ready.await.is_err() {
                        return None;
                    }
                }
            }
        }
    };
    tokio::select! {
        biased;
        reason = Box::pin(requested) => {
            if reason.is_some() {
                stop.cancel();
            }
            (execution.await, reason)
        }
        result = &mut execution => (result, None),
    }
}
fn write_atomic(p: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, p)
}

/// `<log_dir>/status.json`, rewritten as the run goes.
pub fn write_status(log_dir: &Path, s: &Summary) -> std::io::Result<()> {
    let v = serde_json::to_vec_pretty(s).map_err(std::io::Error::other)?;
    write_atomic(&log_dir.join(STATUS_FILE), &v)
}

/// `<log_dir>/summary.json` and the final `status.json`.
pub fn write_final(log_dir: &Path, s: &Summary) -> std::io::Result<()> {
    write_final_files(log_dir, s)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct BuilderResult<S> {
    #[serde(flatten)]
    summary: S,
    delivery: Option<u64>,
}

pub(crate) fn write_builder_final(dir: &Path, s: &Summary, seq: u64) -> std::io::Result<()> {
    write_final_files(
        dir,
        &BuilderResult {
            summary: s,
            delivery: Some(seq),
        },
    )
}

pub(crate) fn write_builder_progress(dir: &Path, s: &Summary, seq: u64) -> std::io::Result<()> {
    let bytes = serde_json::to_vec_pretty(&BuilderResult {
        summary: s,
        delivery: Some(seq),
    })
    .map_err(std::io::Error::other)?;
    write_atomic(&dir.join(STATUS_FILE), &bytes)
}

/// The claim already checked request.json against this exact envelope.
/// Only this delivery's own local steps can turn a requested stop into a fail.
pub(crate) fn saved_progress(dir: &Path, job: &BuildJob, host: &str, seq: u64) -> Option<Summary> {
    let bytes = std::fs::read(dir.join(STATUS_FILE)).ok()?;
    let saved: BuilderResult<Summary> = serde_json::from_slice(&bytes).ok()?;
    let s = saved.summary;
    (saved.delivery == Some(seq)
        && s.id == job.id
        && s.host == host
        && s.repo == job.repo
        && s.head.as_ref() == Some(&job.head)
        && s.base == job.base
        && s.worktree == job.worktree
        && s.status == BuildStatus::Running
        && s.reused.is_none())
    .then_some(s)
}

pub(crate) fn matches_request(job: &BuildJob, run: &Summary) -> bool {
    job.id == run.id
        && job.repo == run.repo
        && Some(&job.head) == run.head.as_ref()
        && job.base == run.base
        && Some(&job.requester) == run.requester.as_ref()
}

/// Under the idle guard, recover a progress write that preceded its hub
/// update. A failed local write can also leave an older snapshot behind.
pub(crate) fn recover_progress(dir: &Path, run: &Summary, seq: u64) -> Option<Summary> {
    let job = crate::service::saved_request(dir)?;
    if !matches_request(&job, run) || job.worktree != run.worktree {
        return None;
    }
    let saved = saved_progress(dir, &job, &run.host, seq)?;
    // Starting and finishing a step can have the same wall_ms and row count.
    let completed = |s: &Summary| {
        s.steps
            .iter()
            .filter(|step| step.status != StepStatus::Running)
            .count()
    };
    (saved.attempt.is_some()
        && (saved.attempt > run.attempt
            || (saved.attempt == run.attempt
                && saved.wall_ms >= run.wall_ms
                && saved.steps.len() >= run.steps.len()
                && completed(&saved) >= completed(run)
                && (run.ended_at.is_none() || saved.ended_at.is_some()))))
    .then_some(saved)
}

pub(crate) fn saved_builder_result(
    dir: &Path,
    id: &str,
    required_delivery: Option<u64>,
) -> Option<Summary> {
    saved_builder_generation(dir, id)
        .filter(|(_, delivery)| required_delivery.is_none_or(|seq| *delivery == Some(seq)))
        .map(|(summary, _)| summary)
}

pub(crate) fn saved_builder_generation(dir: &Path, id: &str) -> Option<(Summary, Option<u64>)> {
    let bytes = std::fs::read(dir.join(SUMMARY_FILE)).ok()?;
    let saved: BuilderResult<Summary> = serde_json::from_slice(&bytes).ok()?;
    (saved.summary.id == id && saved.summary.status.is_final())
        .then_some((saved.summary, saved.delivery))
}

fn write_final_files(log_dir: &Path, result: &impl serde::Serialize) -> std::io::Result<()> {
    let v = serde_json::to_vec_pretty(result).map_err(std::io::Error::other)?;
    write_atomic(&log_dir.join(SUMMARY_FILE), &v)?;
    write_atomic(&log_dir.join(STATUS_FILE), &v)
}

pub fn read_status(log_dir: &Path) -> Option<Summary> {
    let b = std::fs::read(log_dir.join(STATUS_FILE)).ok()?;
    serde_json::from_slice(&b).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_preserves_a_step_completed_in_the_same_millisecond() {
        use crate::admit::tests::{job, summary};
        use hgl_ai_proto::build::StepSummary;

        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        std::fs::write(
            dir.join("request.json"),
            serde_json::to_vec(&job("a")).unwrap(),
        )
        .unwrap();
        let mut running = summary(
            "a",
            "lab1",
            BuildStatus::Running,
            chrono::DateTime::UNIX_EPOCH,
        );
        running.ended_at = None;
        running.attempt = Some(1);
        running
            .steps
            .push(StepSummary::new("check", StepStatus::Running));
        let mut completed = running.clone();
        completed.steps[0].status = StepStatus::Pass;
        write_builder_progress(dir, &running, 7).unwrap();
        assert!(recover_progress(dir, &completed, 7).is_none());
        write_builder_progress(dir, &completed, 7).unwrap();
        assert_eq!(recover_progress(dir, &running, 7), Some(completed));
    }

    #[test]
    fn saved_result_after_handoff_belongs_to_the_redelivered_generation() {
        let dir = tempfile::tempdir().unwrap();
        let s: Summary = serde_json::from_value(serde_json::json!({
            "v": 1, "id": "id", "repo": "repo", "host": "host", "platform": "linux",
            "executor": "local", "status": "pass", "started_at": "now", "log_dir": "", "steps": []
        }))
        .unwrap();
        write_final(dir.path(), &s).unwrap();
        assert!(saved_builder_result(dir.path(), &s.id, None).is_some());
        assert!(saved_builder_result(dir.path(), &s.id, Some(12)).is_none());
        write_builder_final(dir.path(), &s, 12).unwrap();
        assert!(saved_builder_result(dir.path(), &s.id, Some(12)).is_some());
        assert!(saved_builder_result(dir.path(), &s.id, Some(18)).is_none());
    }
}
