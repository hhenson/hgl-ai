//! Portable results shared by requesters and builders.
use crate::build::{BuildStatus, Summary, Tests};
use crate::render::{SHOWN, cut};
use crate::utc_now_stamp;

/// Bound on one message in the hub's copy.
pub const HUB_MESSAGE: usize = 300;
/// Remove paths that only have meaning on the host that ran the build.
pub fn portable(s: &Summary) -> Summary {
    let mut copy = s.clone();
    copy.log_dir.clear();
    for step in &mut copy.steps {
        step.log = None;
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
        s.slot = None;
        s.slot_reason = None;
        s.log_dir.clear();
        s.steps.clear();
        s.resources.clear();
        s.total_steps = None;
        s.errors.clear();
        s.errors_total = 0;
        s.tests = Tests::default();
        s.warnings_total = 0;
        s.warnings.clear();
        s.cxx_cache_unsaved = None;
    }
    for step in &mut s.steps {
        if step.status == crate::build::StepStatus::Running {
            step.status = crate::build::StepStatus::Stopped;
        }
    }
    s.status = if s
        .steps
        .iter()
        .any(|step| step.status == crate::build::StepStatus::Fail)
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

    #[test]
    fn a_long_message_becomes_one_line_cut_at_a_character() {
        // The cut at 297 bytes falls inside the second two-byte character.
        let long = format!(
            "first\n\n  {}\u{e9}\u{e9}{}",
            "x".repeat(286),
            "y".repeat(9)
        );
        let want = format!("first | {}\u{e9}...", "x".repeat(286));
        assert_eq!(cut(&long, HUB_MESSAGE), want);
        assert_eq!(cut(" a\n\n b ", HUB_MESSAGE), "a | b");
    }

    /// r5 on #2914: a checkpoint saved while a step waited at the pool, then
    /// cancelled or written final, reports no wait.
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
        // Every hub write goes through `bounded`.
        let mut stopped = waiting;
        stopped.status = BuildStatus::Stopped;
        assert!(json(&bounded(&stopped)).get("admission").is_none());
    }
}
