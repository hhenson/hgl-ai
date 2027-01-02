//! Portable results shared by requesters and builders.
use crate::build::{BuildStatus, Summary, Tests};
use crate::render::{SHOWN, cut};
use crate::utc_now_stamp;

/// Bound on one message in the hub's copy.
pub const HUB_MESSAGE: usize = 300;

/// Truncate each step's and failed attempt's `artifacts` to `limit` and set `artifacts_total`
/// when cut (hgl-ai#8916, hgl-ai#8918). `0` and `usize::MAX` leave lists uncut.
pub fn bound_artifacts(s: &mut Summary, limit: usize) {
    if limit == 0 || limit == usize::MAX {
        return;
    }
    for step in &mut s.steps {
        cut_artifacts(&mut step.artifacts, &mut step.artifacts_total, limit);
        if let Some(first) = &mut step.first_attempt {
            cut_artifacts(&mut first.artifacts, &mut first.artifacts_total, limit);
        }
    }
}

fn cut_artifacts(artifacts: &mut Vec<String>, total: &mut Option<usize>, limit: usize) {
    let full = total.unwrap_or(artifacts.len()).max(artifacts.len());
    if full > limit {
        artifacts.truncate(limit);
        *total = Some(full);
    }
}

/// Remove paths that only have meaning on the host that ran the build.
pub fn portable(s: &Summary) -> Summary {
    let mut copy = s.clone();
    copy.log_dir.clear();
    for step in &mut copy.steps {
        step.log = None;
    }
    copy
}

/// [`portable`] with each step's and failed attempt's artifact list bounded to `artifacts_listed`.
pub fn portable_with(s: &Summary, artifacts_listed: usize) -> Summary {
    let mut copy = portable(s);
    bound_artifacts(&mut copy, artifacts_listed);
    copy
}

/// The hub's copy: the first [`SHOWN`] errors and failures, messages shortened,
/// and artifact lists bounded to the default limit.
pub fn bounded(s: &Summary) -> Summary {
    bounded_with(s, crate::build::DEFAULT_ARTIFACTS_LISTED)
}

/// [`bounded`] with an explicit per-step artifact list bound (`0` or `usize::MAX` = uncut).
pub fn bounded_with(s: &Summary, artifacts_listed: usize) -> Summary {
    let mut b = portable_with(s, artifacts_listed);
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

    /// hgl-ai#8916, hgl-ai#8918: artifact lists are cut only when longer than the limit,
    /// `artifacts_total` is present only when cut, and `0` / `usize::MAX` leave lists whole.
    #[test]
    fn bound_artifacts_cuts_steps_and_first_attempts_only_above_limit() {
        use crate::build::{FailedAttempt, StepStatus, StepSummary};
        let mut s: Summary = serde_json::from_value(serde_json::json!({
            "v": 1, "id": "20261221-124032-5d415f", "repo": "hgl-ai", "host": "lab1",
            "platform": "linux", "executor": "local", "status": "pass",
            "started_at": "20261221T124201Z", "log_dir": "", "steps": []
        }))
        .unwrap();
        let make = |prefix: &str, n: usize| -> Vec<String> {
            (0..n).map(|i| format!("{prefix}/f{i:04}.json")).collect()
        };
        let mut exact = StepSummary::new("exact", StepStatus::Pass);
        exact.artifacts = make("artifacts/exact", 3);
        let mut cut = StepSummary::new("pack", StepStatus::Pass);
        cut.artifacts = make("artifacts/pack", 5);
        cut.first_attempt = Some(Box::new(FailedAttempt {
            exit: Some(1),
            reason: Some("flaky".into()),
            wall_ms: 10,
            log_bytes: 20,
            errors: 1,
            warnings: 0,
            artifacts: make("artifacts/pack@first", 4),
            artifacts_total: None,
        }));
        s.steps = vec![exact, cut];

        // 0 and usize::MAX mean no cut.
        for uncut_limit in [0, usize::MAX] {
            let uncut = bounded_with(&s, uncut_limit);
            assert_eq!(uncut.steps[0].artifacts.len(), 3);
            assert_eq!(uncut.steps[0].artifacts_total, None);
            assert_eq!(uncut.steps[1].artifacts.len(), 5);
            assert_eq!(uncut.steps[1].artifacts_total, None);
            let first = uncut.steps[1].first_attempt.as_ref().unwrap();
            assert_eq!(first.artifacts.len(), 4);
            assert_eq!(first.artifacts_total, None);
        }

        // Limit 3 leaves exact (3) uncut and cuts pack (5 -> 3, total 5) and first_attempt (4 -> 3, total 4).
        let b = bounded_with(&s, 3);
        assert_eq!(b.steps[0].artifacts.len(), 3);
        assert_eq!(b.steps[0].artifacts_total, None);
        assert_eq!(b.steps[1].artifacts.len(), 3);
        assert_eq!(b.steps[1].artifacts_total, Some(5));
        let first = b.steps[1].first_attempt.as_ref().unwrap();
        assert_eq!(first.artifacts.len(), 3);
        assert_eq!(first.artifacts_total, Some(4));

        // Cutting again to a smaller limit preserves the true full total.
        let smaller = bounded_with(&b, 2);
        assert_eq!(smaller.steps[1].artifacts.len(), 2);
        assert_eq!(smaller.steps[1].artifacts_total, Some(5));
        assert_eq!(
            smaller.steps[1]
                .first_attempt
                .as_ref()
                .unwrap()
                .artifacts
                .len(),
            2
        );
        assert_eq!(
            smaller.steps[1]
                .first_attempt
                .as_ref()
                .unwrap()
                .artifacts_total,
            Some(4)
        );
    }

    #[test]
    fn check_artifacts_total_validates_contract_examples() {
        let ok: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../contracts/builder/summary.v1.examples/ok/bounded-artifacts.json"
        ))
        .unwrap();
        assert!(crate::build::check_artifacts_total(&ok["steps"]).unwrap());
        let bad: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../contracts/builder/summary.v1.examples/reader-bad/artifacts-total-not-greater.json"
        ))
        .unwrap();
        assert!(crate::build::check_artifacts_total(&bad["steps"]).is_err());
        let null_total = serde_json::json!([
            {"name": "pack", "status": "pass", "artifacts": ["artifacts/pack/a"], "artifacts_total": null}
        ]);
        assert!(crate::build::check_artifacts_total(&null_total).is_err());
    }

    /// hgl-ai#8916: a contracts-scale pack (6,746 files) shrinks from ~600 KB to a few KB.
    #[test]
    fn contracts_scale_summary_is_bounded_and_matches_schema() {
        use crate::build::{DEFAULT_ARTIFACTS_LISTED, StepStatus, StepSummary};
        let mut s: Summary = serde_json::from_value(serde_json::json!({
            "v": 1, "id": "20270102-104346-20f2be", "repo": "hgl-ai", "host": "lab1",
            "platform": "linux", "executor": "local", "status": "pass",
            "started_at": "20270102T104346Z", "log_dir": "", "steps": []
        }))
        .unwrap();
        let mut pack = StepSummary::new("pack", StepStatus::Pass);
        pack.artifacts = (0..6745)
            .map(|i| {
                format!(
                    "artifacts/pack/contracts/builder/doc.builder.build.v2.examples/ok/item-{i:04}.json"
                )
            })
            .collect();
        pack.artifacts.push("artifacts/pack/tests.toml".into());
        s.steps.push(pack);

        let before = serde_json::to_vec(&bounded_with(&s, usize::MAX)).unwrap();
        let after_summary = bounded_with(&s, DEFAULT_ARTIFACTS_LISTED);
        let after = serde_json::to_vec(&after_summary).unwrap();
        assert!(before.len() > 500_000, "before={}", before.len());
        assert!(after.len() < 4_000, "after={}", after.len());
        assert_eq!(
            after_summary.steps[0].artifacts.len(),
            DEFAULT_ARTIFACTS_LISTED
        );
        assert_eq!(after_summary.steps[0].artifacts_total, Some(6746));

        let mut val = serde_json::to_value(&after_summary).unwrap();
        val.as_object_mut().unwrap().remove("tests");
        let issues = hgl_ai_kit::testing::player::Contracts::built()
            .unwrap()
            .check_value("summary.v1", &val);
        assert!(issues.is_empty(), "{issues:?}");
    }
}
