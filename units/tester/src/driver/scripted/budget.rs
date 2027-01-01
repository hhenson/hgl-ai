//! A run of which one step can never have the memory that it asks for is refused before any
//! step starts (hgl-ai#8447).
use super::*;
use crate::driver::admission::Host;
use crate::recipe::{Run, StepTrigger};

const POOL: u64 = 16 << 30;

/// A run in a pool of 16 GiB, of steps each with its `memcap_gb`.
fn build(steps: &[(&str, u64, &[&str])]) -> Build {
    let plain: Vec<_> = steps
        .iter()
        .map(|&(name, _, needs)| (name, needs))
        .collect();
    let mut build = Build::new(&plain);
    for (step, (_, gib, _)) in build.recipe.steps.iter_mut().zip(steps) {
        step.memcap_gb = Some(*gib);
    }
    build.opts.admission = Some(Host::new(POOL, 16, true).build());
    // As for a Ready.
    build.opts.keep_going = true;
    build
}

fn explicit(step: &str, gib: u64) -> String {
    format!(
        "step {step} requests {} bytes, host step budget is {POOL} bytes. In tests.toml, lower the `memcap_gb = {gib}` line for this step",
        gib << 30
    )
}

/// No step started, each has its row, and `step` is the one that says `why`.
fn assert_refused(build: &Build, step: &str, why: &str) {
    for (s, ran) in [
        run::<1>(build, &Cancel::default()),
        run::<3>(build, &Cancel::default()),
    ] {
        assert!(ran.is_empty(), "{ran:?}");
        assert_eq!(s.status, BuildStatus::NotRun);
        assert_eq!(s.reason.as_deref(), Some(why));
        assert!(s.ended_at.is_some());
        let names = s.steps.iter().map(|st| &st.name);
        assert!(names.eq(build.recipe.steps.iter().map(|step| &step.name)));
        assert_eq!(s.total_steps, Some(s.steps.len() as u32));
        let other = format!("not run: {step} can never fit this host's step budget");
        for st in s.steps.iter().filter(|st| st.status == StepStatus::NotRun) {
            let want = if st.name == step { why } else { &other };
            assert_eq!(st.reason.as_deref(), Some(want), "{}", st.name);
        }
    }
}

/// hgl-ai#3548: the run of a planned Ready has the plan's rows one for one, also where it is
/// refused. What the plan leaves out stays as the plan says.
#[test]
fn a_refused_planned_release_keeps_every_row_of_its_plan() {
    use StepStatus::{NotRun, Skipped};
    let mut build = build(&[
        ("small", 1, &[]),
        ("docs", 1, &[]),
        ("large", 24, &["small"]),
        ("train", 32, &[]),
    ]);
    build.recipe.steps[1].paths = Some(vec!["docs/**".into()]);
    build.recipe.steps[3].on = Some(vec![StepTrigger::Train]);
    (build.opts.release, build.opts.ready) = (true, true);
    let plan = serde_json::json!([
        {"name":"small"},
        {"name":"docs","selection":"unrelated"},
        {"name":"large"},
        {"name":"train","trigger_skip":"trigger-mismatch","left_for":"train"}
    ]);
    build.opts.plan = Some(serde_json::from_value(plan.clone()).unwrap());
    assert_refused(&build, "large", &explicit("large", 24));
    let (s, _) = run::<1>(&build, &Cancel::default());
    assert_eq!(statuses(&s), [NotRun, Skipped, NotRun, Skipped]);
    let rows = serde_json::to_value(&s.steps).unwrap();
    for (row, planned) in rows
        .as_array()
        .unwrap()
        .iter()
        .zip(plan.as_array().unwrap())
    {
        for key in ["name", "selection", "trigger_skip", "left_for"] {
            assert_eq!(row[key], planned[key], "{row}");
        }
    }
}

#[test]
fn a_step_that_can_never_fit_refuses_the_run_before_the_first_step() {
    let steps: [(&str, u64, &[&str]); 2] = [("small", 1, &[]), ("large", 24, &["small"])];
    let mut build = build(&steps);
    for keep_going in [true, false] {
        build.opts.keep_going = keep_going;
        assert_refused(&build, "large", &explicit("large", 24));
    }
}

#[test]
fn the_refusal_names_the_first_step_with_the_largest_limit() {
    let build = build(&[
        ("small", 1, &[]),
        ("large", 24, &[]),
        ("largest", 32, &[]),
        ("tie", 32, &[]),
    ]);
    assert_refused(&build, "largest", &explicit("largest", 32));
}

#[test]
fn an_estimate_that_can_never_fit_refuses_the_run_too() {
    let mut build = build(&[("small", 1, &[]), ("jobs", 1, &[])]);
    let jobs = &mut build.recipe.steps[1];
    (jobs.memcap_gb, jobs.jobs, jobs.memory_per_job_mib) = (None, Some(8), Some(3 * 1024));
    let why = format!(
        "step jobs requests {} bytes, host step budget is {POOL} bytes",
        24u64 << 30
    );
    assert_refused(&build, "jobs", &why);
    // A limit that the recipe sets comes first, also where it is the smaller one.
    build.recipe.steps[0].memcap_gb = Some(20);
    assert_refused(&build, "small", &explicit("small", 20));
}

/// The next retry goes by this one, so it has the passes before it.
#[test]
fn a_refused_retry_keeps_the_steps_that_passed_before() {
    use crate::plan::resume::{Resume, remaining};
    let mut build = build(&[("small", 1, &[]), ("large", 24, &[])]);
    let source = serde_json::json!({"id":"first","steps":[
        {"name":"small","status":"pass","wall_ms":1,"unchanged":true,
         "tests":{"passed":5,"skipped":0,"failed":0}},
        {"name":"large","status":"not-run"}
    ]});
    build.opts.resume = Some(Resume::from_run(&source).unwrap());
    assert_refused(&build, "large", &explicit("large", 24));
    let (s, _) = run::<1>(&build, &Cancel::default());
    assert_eq!(statuses(&s), [StepStatus::Pass, StepStatus::NotRun]);
    assert_eq!(s.steps[0].carried_from.as_deref(), Some("first"));
    assert_eq!(s.tests.passed, 5);
    let mut run = serde_json::to_value(&s).unwrap();
    (run["build"], run["recipe_rev"]) = ("build".into(), 7.into());
    assert_eq!(remaining(&run).unwrap(), ["large"]);
}

#[test]
fn only_a_step_that_is_due_refuses_the_run() {
    use StepStatus::{NotRun, Pass, Skipped};
    // The trigger leaves out `night`, so what needs it does not start either.
    let mut build = build(&[
        ("night", 24, &[]),
        ("behind", 24, &["night"]),
        ("other", 1, &[]),
    ]);
    build.opts.release = true;
    build.recipe.steps[0].on = Some(vec![StepTrigger::Nightly]);
    let (s, ran) = run::<1>(&build, &Cancel::default());
    assert_eq!(ran, ["other"]);
    assert_eq!(statuses(&s), [NotRun, Pass]);

    let mut build = self::build(&[("large", 24, &[]), ("other", 1, &[])]);
    build.opts.without = Some("large".into());
    let (s, ran) = run::<1>(&build, &Cancel::default());
    assert_eq!(ran, ["other"]);
    assert_eq!(statuses(&s), [Skipped, Pass]);
}

#[test]
fn a_command_that_cannot_start_still_fails_the_run() {
    let mut build = build(&[("bad", 1, &[]), ("large", 24, &[])]);
    build.recipe.steps[0].run = Run::One("unstartable".into());
    let (s, ran) = run::<1>(&build, &Cancel::default());
    assert!(ran.is_empty());
    assert_eq!(s.status, BuildStatus::Fail);
    assert_eq!(statuses(&s), [StepStatus::Fail, StepStatus::NotRun]);
}

#[test]
fn a_stopped_run_is_stopped_and_not_refused() {
    let build = build(&[("small", 1, &[]), ("large", 24, &[])]);
    let stop = Cancel::default();
    stop.cancel();
    let (s, ran) = run::<1>(&build, &stop);
    assert!(ran.is_empty());
    assert_eq!(s.status, BuildStatus::Stopped);
}

/// Each has an answer for every step: a fixed main runs each once and is not run again, and a
/// finding answers for each of its programs.
#[test]
fn a_fixed_main_and_a_finding_run_the_steps_that_fit() {
    use StepStatus::{NotRun, Pass};
    let mut build = build(&[("large", 24, &[]), ("other", 1, &[])]);
    let rows = serde_json::json!([
        {"name":"large","status":"planned"}, {"name":"other","status":"planned"}
    ]);
    build.opts.main = Some(serde_json::from_value(rows).unwrap());
    let check = |build: &Build| {
        let (s, ran) = run::<1>(build, &Cancel::default());
        assert_eq!(ran, ["other"]);
        assert_eq!(statuses(&s), [NotRun, Pass]);
        assert_eq!(s.steps[0].reason, Some(explicit("large", 24)));
    };
    check(&build);
    build.opts.main = None;
    build.opts.program_ids = Some(Default::default());
    check(&build);
}
