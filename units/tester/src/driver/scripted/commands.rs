//! A step whose `run` no host can start fails the run before any step starts (hgl-ai#7140).
use std::sync::Mutex;

use super::*;
use crate::recipe::Run;

const WHY: &str = "test command cannot start: `unstartable` is not accepted";

/// A run of `steps`, those in `bad` with a command that cannot start.
fn build(steps: &[(&str, &[&str])], bad: &[&str]) -> Build {
    let mut build = Build::new(steps);
    for step in &mut build.recipe.steps {
        if bad.contains(&step.name.as_str()) {
            step.run = Run::One("unstartable".into());
        }
    }
    build.opts.keep_going = true;
    build
}

/// The result, and the steps that were started.
fn run<const WIDTH: usize>(build: &Build, cancel: &Cancel) -> (Summary, Vec<String>) {
    let ran = Mutex::new(Vec::new());
    let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
        ran.lock().unwrap().push(step.name.clone());
        pass()
    });
    let s = build.run::<WIDTH>(&exec, cancel, |_| {}).summary;
    (s, ran.into_inner().unwrap())
}

#[test]
fn a_fixed_main_runs_every_step_that_does_not_need_the_refused_one() {
    use StepStatus::{Fail, Pass, Skipped};
    let steps: [(&str, &[&str]); 3] = [("bad", &[]), ("after", &["bad"]), ("other", &[])];
    let mut build = build(&steps, &["bad"]);
    let rows: Vec<_> = steps
        .iter()
        .map(|(name, _)| serde_json::json!({"name":name,"status":"planned"}))
        .collect();
    build.opts.main = Some(serde_json::from_value(rows.into()).unwrap());
    for (s, ran) in [
        run::<1>(&build, &Cancel::default()),
        run::<3>(&build, &Cancel::default()),
    ] {
        assert_eq!(ran, ["other"]);
        assert_eq!(s.status, BuildStatus::Fail);
        assert_eq!(statuses(&s), [Fail, Skipped, Pass]);
        assert_eq!(s.steps[0].reason.as_deref(), Some(WHY));
        assert!(s.steps[1].reason.is_some());
    }
}

#[test]
fn a_command_that_cannot_start_fails_the_run_before_any_step_starts() {
    use StepStatus::{Fail, NotRun};
    let build = build(
        &[
            ("first", &[]),
            ("bad", &["first"]),
            ("after", &["bad"]),
            ("worse", &[]),
        ],
        &["bad", "worse"],
    );
    for (s, ran) in [
        run::<1>(&build, &Cancel::default()),
        run::<3>(&build, &Cancel::default()),
    ] {
        assert!(ran.is_empty(), "{ran:?}");
        assert_eq!(s.status, BuildStatus::Fail);
        assert!(s.ended_at.is_some());
        assert_eq!(statuses(&s), [NotRun, Fail, NotRun, Fail]);
        let reasons: Vec<_> = s.steps.iter().map(|st| st.reason.as_deref()).collect();
        let left_out = Some("not run: bad failed before it");
        assert_eq!(reasons, [left_out, Some(WHY), left_out, Some(WHY)]);
        // The note to the author has the failed tests, each by the name of its step.
        let failures = s.tests.failures.iter();
        let told: Vec<_> = failures
            .map(|f| (f.step.as_str(), f.name.as_str(), f.message.as_str()))
            .collect();
        assert_eq!(told, [("bad", "bad", WHY), ("worse", "worse", WHY)]);
        assert_eq!(s.tests.failed, 2);
    }
}

#[test]
fn only_the_commands_of_steps_that_are_due_are_checked() {
    use StepStatus::{NotRun, Pass, Skipped};
    // The trigger leaves out `night`, so what needs it does not start either.
    let mut build = build(
        &[
            ("night", &[]),
            ("behind", &["night"]),
            ("further", &["behind"]),
            ("other", &[]),
        ],
        &["night", "behind", "further"],
    );
    build.opts.release = true;
    build.recipe.steps[0].on = Some(vec![crate::recipe::StepTrigger::Nightly]);
    let (s, ran) = run::<1>(&build, &Cancel::default());
    assert_eq!(ran, ["other"]);
    assert_eq!(s.status, BuildStatus::NotRun);
    assert_eq!(statuses(&s), [NotRun, Skipped, Pass]);

    // An override can leave out the step that cannot start.
    let mut build = self::build(&[("bad", &[]), ("after", &["bad"])], &["bad"]);
    build.opts.without = Some("bad".into());
    let (s, ran) = run::<1>(&build, &Cancel::default());
    assert_eq!(ran, ["after"]);
    assert_eq!(s.status, BuildStatus::Pass);
    assert_eq!(statuses(&s), [Skipped, Pass]);
}

#[test]
fn a_stopped_run_and_a_finding_are_not_judged_by_their_commands() {
    let mut build = build(&[("bad", &[]), ("other", &[])], &["bad"]);
    let stop = Cancel::default();
    stop.cancel();
    let (s, ran) = run::<1>(&build, &stop);
    assert!(ran.is_empty());
    assert_eq!(s.status, BuildStatus::Stopped);
    // Each program of a finding has its own answer, which the launcher gives.
    build.opts.program_ids = Some(Default::default());
    let (_, ran) = run::<1>(&build, &Cancel::default());
    assert_eq!(ran, ["bad", "other"]);
}
