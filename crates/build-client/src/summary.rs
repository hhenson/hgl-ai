//! Portable results shared by requesters and builders.
use hgl_ai_proto::build::{BuildStatus, Summary, Tests};
use hgl_ai_proto::render::SHOWN;
use hgl_ai_proto::utc_now_stamp;

/// Bound on one message in the hub's copy.
pub const HUB_MESSAGE: usize = 300;
/// One inline retry, plus room for a previous delivery interrupted by shutdown.
pub const PREVIOUS_ATTEMPTS: usize = 2;
const ATTEMPT_STEPS: usize = 256;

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
    s
}
/// Only after the executor has reaped its workers. An earlier failure
/// still judges the head, as at the handover deadline.
pub fn cancelled(mut s: Summary, reason: &str) -> Summary {
    // A stop can win after admission copied an answer from the leader.
    // No step of that execution belongs to the cancelled follower.
    if s.reused.take().is_some() {
        s.checkout_sha = None;
        s.tree = None;
        s.source_head = None;
        s.base_sha = None;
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
