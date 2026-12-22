//! Portable results shared by requesters and builders.
use hgl_ai_proto::build::{BuildStatus, Summary, Tests};
use hgl_ai_proto::render::SHOWN;
use hgl_ai_proto::utc_now_stamp;

/// Bound on one message in the hub's copy.
pub const HUB_MESSAGE: usize = 300;
/// One inline retry, plus room for a previous delivery interrupted by shutdown.
pub const PREVIOUS_ATTEMPTS: usize = 2;
const ATTEMPT_STEPS: usize = 256;

/// Start with an empty current result. Only prior measurements cross the
/// boundary, never the checkout, counts or verdict inputs of the old drive.
pub fn next_attempt(fresh: &mut Summary, previous: &Summary, now: &str) {
    let number = previous.attempt.unwrap_or(1);
    fresh.attempt = Some(number.saturating_add(1));
    fresh.started_at = now.to_owned();
    fresh
        .previous_attempts
        .clone_from(&previous.previous_attempts);
    if fresh
        .previous_attempts
        .last()
        .is_none_or(|a| a.number != number)
    {
        fresh.previous_attempts.push(attempt(previous, now));
    }
}

/// Capture the timing and log index before a requeue resets the queue clock.
pub fn attempt(previous: &Summary, now: &str) -> hgl_ai_proto::build::BuildAttempt {
    use hgl_ai_proto::build::{AttemptStep, BuildAttempt, StepStatus};
    BuildAttempt {
        host: previous.host.clone(),
        number: previous.attempt.unwrap_or(1),
        started_at: previous.started_at.clone(),
        ended_at: previous.ended_at.clone().unwrap_or_else(|| now.to_owned()),
        wall_ms: previous.wall_ms,
        tree: previous.tree.clone(),
        total_steps: previous.total_steps,
        steps: previous
            .steps
            .iter()
            .map(|s| AttemptStep {
                name: s.name.clone(),
                index: s.index,
                status: match s.status {
                    StepStatus::Running => StepStatus::Stopped,
                    status => status,
                },
                exit: s.exit,
                wall_ms: s.wall_ms,
                start_offset_ms: s.start_offset_ms,
                admission_wait_ms: s.admission_wait_ms,
                errors: s.errors,
                warnings: s.warnings,
                log_bytes: (s.log.is_some() || s.log_bytes > 0).then_some(s.log_bytes),
                first_log_bytes: s.first_attempt.as_ref().map(|first| first.log_bytes),
            })
            .collect(),
    }
}

/// Remove paths that only have meaning on the host that ran the build.
pub fn portable(s: &Summary) -> Summary {
    let mut copy = s.clone();
    copy.log_dir.clear();
    for step in &mut copy.steps {
        step.log = None;
    }
    let history = &mut copy.previous_attempts;
    history.drain(..history.len().saturating_sub(PREVIOUS_ATTEMPTS));
    history.retain(|a| {
        hgl_ai_proto::parse_stamp(&a.started_at).is_some()
            && hgl_ai_proto::parse_stamp(&a.ended_at).is_some()
    });
    for attempt in history {
        if hgl_ai_proto::build::builder_inbox(&attempt.host).is_err() {
            attempt.host.clear();
        }
        attempt.tree = attempt
            .tree
            .take()
            .filter(|t| hgl_ai_proto::check_head(t).is_ok());
        attempt.steps.truncate(ATTEMPT_STEPS);
        attempt.steps.retain(|s| crate::recipe::name_ok(&s.name));
    }
    copy
}

/// The hub's copy: the first [`SHOWN`] errors and failures, messages shortened.
pub fn bounded(s: &Summary) -> Summary {
    let mut b = portable(s);
    // A record that is no longer running waits for nothing (hgl-ai#2904).
    if b.status != BuildStatus::Running {
        b.admission = None;
    }
    b.errors.truncate(SHOWN);
    b.tests.failures.truncate(SHOWN);
    for e in &mut b.errors {
        e.message = cut(&e.message, HUB_MESSAGE);
    }
    for f in &mut b.tests.failures {
        f.message = cut(&f.message, HUB_MESSAGE);
    }
    b
}

/// One line of at most `width` bytes: newlines become ` | `.
fn cut(s: &str, width: usize) -> String {
    let flat: String = s
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" | ");
    if flat.len() <= width {
        return flat;
    }
    let mut end = width.saturating_sub(3);
    while !flat.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &flat[..end])
}

/// A finished summary of a build that did not run.
pub fn not_run(mut s: Summary, reason: impl Into<String>) -> Summary {
    s.status = BuildStatus::NotRun;
    s.reason = Some(reason.into());
    s.ended_at = Some(utc_now_stamp());
    s.admission = None;
    s
}
/// Only after the executor has reaped its workers. An earlier failure
/// still judges the head, as at the handover deadline.
pub fn cancelled(mut s: Summary, reason: &str) -> Summary {
    // A checkpoint saved while a step waited at the pool keeps that wait.
    s.admission = None;
    // A stop can win after admission copied an answer from the leader.
    // No step of that execution belongs to the cancelled follower.
    if s.reused.take().is_some() {
        s.checkout_sha = None;
        s.tree = None;
        s.source_head = None;
        s.base_sha = None;
        s.base_tree = None;
        s.slot = None;
        s.log_dir.clear();
        s.steps.clear();
        s.total_steps = None;
        s.errors.clear();
        s.errors_total = 0;
        s.tests = Tests::default();
        s.warnings_total = 0;
        s.warnings.clear();
    }
    for step in &mut s.steps {
        if step.status == hgl_ai_proto::build::StepStatus::Running {
            step.status = hgl_ai_proto::build::StepStatus::Stopped;
        }
    }
    s.status = if s
        .steps
        .iter()
        .any(|step| step.status == hgl_ai_proto::build::StepStatus::Fail)
    {
        BuildStatus::Fail
    } else {
        BuildStatus::Stopped
    };
    s.reason = Some(reason.into());
    s.not_run_cause = None;
    s.ended_at.get_or_insert_with(utc_now_stamp);
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// r5 on #2914: a checkpoint saved while a step waited at the pool, then
    /// cancelled, stopped by orphan recovery or written final, reports no wait.
    #[test]
    fn a_saved_wait_is_gone_from_every_record_that_is_not_running() {
        let waiting: Summary = serde_json::from_value(serde_json::json!({
            "v": 1, "id": "20261221-124032-5d415f", "repo": "demo", "host": "lab1",
            "platform": "linux", "executor": "local", "status": "running",
            "started_at": "20261221T124201Z", "log_dir": "", "steps": [],
            "admission": {"step": "fmt", "reason": "backfill", "request_bytes": 1,
                "pool_bytes": 2}
        }))
        .unwrap();
        assert!(bounded(&waiting).admission.is_some(), "still running");
        let json = |s: &Summary| serde_json::to_value(s).unwrap();
        let cancelled = cancelled(waiting.clone(), "stopped");
        assert!(json(&cancelled).get("admission").is_none());
        let not_run = not_run(waiting.clone(), "no");
        assert!(json(&not_run).get("admission").is_none());
        // orphan::stop and every hub write go through `bounded`.
        let mut stopped = waiting;
        stopped.status = BuildStatus::Stopped;
        assert!(json(&bounded(&stopped)).get("admission").is_none());
    }
}
