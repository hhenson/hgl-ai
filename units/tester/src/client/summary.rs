//! Portable results shared by requesters and builders.
use crate::build::{BuildStatus, StepSummary, Summary, Tests};
use crate::render::SHOWN;
use crate::utc_now_stamp;
use std::collections::HashMap;
use std::path::Path;

/// Bound on one message in the hub's copy.
pub const HUB_MESSAGE: usize = 300;

#[cfg(test)]
std::thread_local! {
    pub(crate) static FAILURE_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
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

/// The hub's copy: the first [`SHOWN`] errors, messages shortened, and the first [`SHOWN`]
/// failures of each step, so that no failed step hides another's. The driver has bounded
/// their messages (`driver/failed.rs`).
pub fn bounded(s: &Summary) -> Summary {
    shared(s, &[])
}

/// [`bounded`] for a host whose directories are `roots`: no text names one of them. A
/// reason is the tester's own words and names no other path of the host either. What a
/// test or compiler printed is evidence and keeps its other paths.
pub fn shared(s: &Summary, roots: &[&Path]) -> Summary {
    let mut b = s.clone();
    b.log_dir.clear();
    if b.status != BuildStatus::Running {
        b.waiting_jobs.clear();
        b.held_jobs.clear();
        b.admission = None;
    }
    b.errors.truncate(SHOWN);
    let mut of_step = HashMap::<String, usize>::new();
    b.tests.failures.retain(|f| {
        #[cfg(test)]
        FAILURE_VISITS.with(|visits| visits.set(visits.get() + 1));
        let n = of_step.entry(f.step.clone()).or_default();
        *n += 1;
        *n <= SHOWN
    });
    let named: Vec<_> = roots.iter().map(|root| (*root, "[path]")).collect();
    let cleaned = |text: &str| crate::redact::local(text, &named, HUB_MESSAGE);
    let clean = |field: &mut String| *field = cleaned(field);
    let optional = |field: &mut Option<String>| {
        if let Some(text) = field {
            clean(text)
        }
    };
    // Clipping, escaping or masking a filename would break byte-range
    // lookup. Publish an opaque selector in those cases.
    let source = |field: &mut Option<String>| {
        if let Some(path) = field {
            let cleaned = cleaned(path);
            *path = if path.starts_with("artifacts/") && cleaned != *path {
                crate::log::report_reference(path)
            } else {
                cleaned
            };
        }
    };
    clean_reason(&mut b.reason, roots);
    clean_steps(&mut b.steps, roots);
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
        // A short root can grow when it becomes [path].
        f.message = crate::reason::fit(crate::redact::shared_lines(&f.message, roots));
        source(&mut f.source);
    }
    for (mut code, count) in std::mem::take(&mut b.warnings).into_iter().take(SHOWN) {
        clean(&mut code);
        *b.warnings.entry(code).or_default() += count;
    }
    b
}

/// Project just the step rows for a progress update.
pub(crate) fn shared_steps(steps: &[StepSummary], roots: &[&Path]) -> Vec<StepSummary> {
    let mut steps = steps.to_vec();
    clean_steps(&mut steps, roots);
    steps
}

fn clean_reason(reason: &mut Option<String>, roots: &[&Path]) {
    if let Some(text) = reason {
        *text = crate::redact::shared(text, roots, HUB_MESSAGE);
    }
}

fn clean_steps(steps: &mut [StepSummary], roots: &[&Path]) {
    let named: Vec<_> = roots.iter().map(|root| (*root, "[path]")).collect();
    for step in steps {
        clean_reason(&mut step.reason, roots);
        step.name = crate::redact::local(&step.name, &named, HUB_MESSAGE);
        step.log = None;
        // Byte-range requests use diagnostic sources and the local inventory.
        // The inventory itself can contain thousands of names per suite.
        step.artifacts.clear();
        if let Some(first) = &mut step.first_attempt {
            clean_reason(&mut first.reason, roots);
            first.artifacts.clear();
        }
    }
}

/// A finished summary of a build that did not run.
pub fn not_run(mut s: Summary, reason: impl Into<String>) -> Summary {
    s.waiting_jobs.clear();
    s.held_jobs.clear();
    s.admission = None;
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
