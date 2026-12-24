//! Portable results shared by requesters and builders.
use crate::build::{BuildStatus, Summary, Tests};
use crate::render::SHOWN;
use crate::utc_now_stamp;
use std::collections::HashMap;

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

/// The hub's copy: the first [`SHOWN`] errors, messages shortened, and the first [`SHOWN`]
/// failures of each step, so that no failed step hides another's. The driver has bounded
/// their messages (`driver/failed.rs`).
pub fn bounded(s: &Summary) -> Summary {
    let mut b = portable(s);
    b.errors.truncate(SHOWN);
    let mut of_step = HashMap::<String, usize>::new();
    b.tests.failures.retain(|f| {
        let n = of_step.entry(f.step.clone()).or_default();
        *n += 1;
        *n <= SHOWN
    });
    let clean = |field: &mut String| {
        *field = crate::redact::single_line(field, HUB_MESSAGE);
    };
    let optional = |field: &mut Option<String>| {
        if let Some(text) = field {
            clean(text)
        }
    };
    // Clipping, escaping or masking a filename would break byte-range
    // lookup. Publish an opaque selector in those cases.
    let source = |field: &mut Option<String>| {
        if let Some(path) = field {
            let cleaned = crate::redact::single_line(path, HUB_MESSAGE);
            *path = if path.starts_with("artifacts/") && cleaned != *path {
                crate::log::report_reference(path)
            } else {
                cleaned
            };
        }
    };
    optional(&mut b.reason);
    for step in &mut b.steps {
        optional(&mut step.reason);
        clean(&mut step.name);
        // Byte-range requests use diagnostic sources and the local inventory.
        // The inventory itself can contain thousands of names per suite.
        step.artifacts.clear();
        if let Some(first) = &mut step.first_attempt {
            optional(&mut first.reason);
            first.artifacts.clear();
        }
    }
    for e in &mut b.errors {
        clean(&mut e.step);
        clean(&mut e.message);
        optional(&mut e.file);
        optional(&mut e.code);
        source(&mut e.source);
    }
    for f in &mut b.tests.failures {
        clean(&mut f.step);
        clean(&mut f.name);
        f.message = crate::redact::lines(&f.message);
        source(&mut f.source);
    }
    for (mut code, count) in std::mem::take(&mut b.warnings).into_iter().take(SHOWN) {
        clean(&mut code);
        *b.warnings.entry(code).or_default() += count;
    }
    b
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
