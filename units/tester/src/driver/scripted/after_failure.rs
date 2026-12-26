//! What a run does after a step fails for good (`after_failure`, hgl-ai#5711).
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use super::*;
use crate::config::AfterFailure;
use crate::driver::{FailurePolicy, FailureSource};

const MIN_MS: u64 = 60_000;

fn fail() -> StepRun {
    StepRun {
        exit: Some(1),
        ..Default::default()
    }
}

fn parallel_build(names: &[&str]) -> Build {
    let steps: Vec<_> = names.iter().map(|&n| (n, &[][..])).collect();
    let mut build = Build::new(&steps);
    for step in &mut build.recipe.steps {
        step.parallel_safe = true;
    }
    build.opts.release = true;
    build.opts.keep_going = true;
    build
}

#[test]
fn finish_running_finishes_siblings_and_starts_only_short_steps() {
    use StepStatus::{Fail, NotRun, Pass};
    let names = [
        "fail", "running", "long", "boundary", "over", "unknown", "short",
    ];
    let mut build = parallel_build(&names);
    build.opts.after_failure = Some(FailureSource::fixed(AfterFailure::FinishRunning, 5));
    build.opts.step_usual_ms = BTreeMap::from([
        ("running".into(), 26 * MIN_MS),
        ("long".into(), 26 * MIN_MS),
        ("boundary".into(), 5 * MIN_MS),
        ("over".into(), 5 * MIN_MS + 1),
        ("short".into(), 2 * MIN_MS),
    ]);

    let running_started = Gate::new();
    let finish_running = Gate::new();
    let fail_attempts = AtomicUsize::new(0);
    let ran = Mutex::new(BTreeSet::new());
    let exec = Script(|step: &StepSpec, _: &Path, cancel: &Cancel| {
        ran.lock().unwrap().insert(step.name.clone());
        match step.name.as_str() {
            "running" => {
                running_started.open();
                finish_running.wait();
                assert!(!cancel.is_cancelled(), "running step must not be cancelled");
                pass()
            }
            "fail" => {
                if fail_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    running_started.wait();
                }
                fail()
            }
            "boundary" | "short" => {
                // Short steps may start even while `running` is still in flight.
                if step.name == "short" {
                    finish_running.open();
                }
                pass()
            }
            other => panic!("step {other} should not have started after failure"),
        }
    });
    let summary = build.run::<2>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(summary.status, BuildStatus::Fail);
    assert_eq!(fail_attempts.into_inner(), 2);
    assert_eq!(
        statuses(&summary),
        [Fail, Pass, NotRun, Pass, NotRun, NotRun, Pass]
    );
    let why = Some("not run: fail failed before it");
    for index in [2, 4, 5] {
        let name = &summary.steps[index].name;
        assert_eq!(summary.steps[index].reason.as_deref(), why, "{name}");
    }
    let want = BTreeSet::from(["boundary", "fail", "running", "short"].map(String::from));
    assert_eq!(ran.into_inner().unwrap(), want);
}

#[test]
fn finish_running_with_zero_minutes_starts_no_waiting_steps() {
    use StepStatus::{Fail, NotRun, Pass};
    let mut build = parallel_build(&["fail", "running", "instant"]);
    build.opts.after_failure = Some(FailureSource::fixed(AfterFailure::FinishRunning, 0));
    build.opts.step_usual_ms = BTreeMap::from([("instant".into(), 0)]);

    let started = Gate::new();
    let release = Gate::new();
    let fail_attempts = AtomicUsize::new(0);
    let exec = Script(
        |step: &StepSpec, _: &Path, cancel: &Cancel| match step.name.as_str() {
            "running" => {
                started.open();
                release.wait();
                assert!(!cancel.is_cancelled());
                pass()
            }
            "fail" => {
                if fail_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    started.wait();
                }
                fail()
            }
            other => panic!("step {other} should not start when after_failure_minutes = 0"),
        },
    );
    let summary = build
        .run::<2>(&exec, &Cancel::default(), |s| {
            if s.steps
                .iter()
                .any(|st| st.name == "instant" && st.status == NotRun)
            {
                release.open();
            }
        })
        .summary;
    assert_eq!(summary.status, BuildStatus::Fail);
    assert_eq!(statuses(&summary), [Fail, Pass, NotRun]);
    let why = Some("not run: fail failed before it");
    assert_eq!(summary.steps[2].reason.as_deref(), why);
}

#[test]
fn flaky_step_that_passes_on_retry_does_not_skip_long_steps() {
    use StepStatus::Pass;
    let mut build = parallel_build(&["flaky", "long", "unknown"]);
    build.opts.after_failure = Some(FailureSource::fixed(AfterFailure::FinishRunning, 5));
    build.opts.step_usual_ms = BTreeMap::from([("long".into(), 30 * MIN_MS)]);

    let attempts = AtomicUsize::new(0);
    let exec = Script(
        |step: &StepSpec, _: &Path, _: &Cancel| match step.name.as_str() {
            "flaky" if attempts.fetch_add(1, Ordering::SeqCst) == 0 => fail(),
            _ => pass(),
        },
    );
    let summary = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(summary.status, BuildStatus::Pass);
    assert!(summary.steps[0].flaky);
    assert_eq!(statuses(&summary), [Pass, Pass, Pass]);
}

#[test]
fn go_on_starts_long_and_unknown_steps_after_failure() {
    use StepStatus::{Fail, Pass};
    let mut build = parallel_build(&["fail", "long", "unknown"]);
    build.opts.after_failure = Some(FailureSource::fixed(AfterFailure::GoOn, 5));
    build.opts.step_usual_ms = BTreeMap::from([("long".into(), 30 * MIN_MS)]);

    let exec = Script(
        |step: &StepSpec, _: &Path, _: &Cancel| {
            if step.name == "fail" { fail() } else { pass() }
        },
    );
    let summary = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(summary.status, BuildStatus::Fail);
    assert_eq!(statuses(&summary), [Fail, Pass, Pass]);
}

#[test]
fn stop_cancels_running_siblings_and_leaves_out_even_short_steps() {
    use StepStatus::{Fail, NotRun, Stopped};
    let mut build = parallel_build(&["busy", "fail", "short"]);
    build.opts.after_failure = Some(FailureSource::fixed(AfterFailure::Stop, 5));
    build.opts.step_usual_ms = BTreeMap::from([("short".into(), 1_000)]);

    let started = Gate::new();
    let attempts = AtomicUsize::new(0);
    let exec = Script(
        |step: &StepSpec, _: &Path, cancel: &Cancel| match step.name.as_str() {
            "busy" => {
                let stop = Gate::new();
                let tx = stop.tx.clone();
                let _hook = cancel.hook(move || tx.send(()).unwrap());
                started.open();
                stop.wait();
                StepRun {
                    stopped: true,
                    ..Default::default()
                }
            }
            "fail" => {
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    started.wait();
                }
                fail()
            }
            other => panic!("step {other} should not start under after_failure = stop"),
        },
    );
    let summary = build.run::<2>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(summary.status, BuildStatus::Fail);
    assert_eq!(attempts.into_inner(), 2);
    assert_eq!(statuses(&summary), [Stopped, Fail, NotRun]);
    let why = Some("not run: fail failed before it");
    assert_eq!(summary.steps[2].reason.as_deref(), why);
}

#[test]
fn stop_during_sibling_retry_keeps_first_attempt_failure() {
    use StepStatus::{Fail, NotRun};
    let mut build = parallel_build(&["busy", "fail", "short"]);
    build.opts.after_failure = Some(FailureSource::fixed(AfterFailure::Stop, 5));
    build.opts.step_usual_ms = BTreeMap::from([("short".into(), 1_000)]);

    let in_retry = Gate::new();
    let busy_attempts = AtomicUsize::new(0);
    let fail_attempts = AtomicUsize::new(0);
    let exec = Script(
        |step: &StepSpec, _: &Path, cancel: &Cancel| match step.name.as_str() {
            "busy" => {
                if busy_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    fail()
                } else {
                    let stop = Gate::new();
                    let tx = stop.tx.clone();
                    let _hook = cancel.hook(move || tx.send(()).unwrap());
                    in_retry.open();
                    stop.wait();
                    StepRun {
                        stopped: true,
                        ..Default::default()
                    }
                }
            }
            "fail" => {
                if fail_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    in_retry.wait();
                }
                fail()
            }
            other => panic!("step {other} should not start under after_failure = stop"),
        },
    );
    let summary = build.run::<2>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(summary.status, BuildStatus::Fail);
    assert_eq!(statuses(&summary), [Fail, Fail, NotRun]);
    let retry_why = summary.steps[0].reason.as_deref();
    assert!(
        retry_why.is_some_and(|r| r.contains("the retry was stopped")),
        "{retry_why:?}"
    );
    let why = Some("not run: fail failed before it");
    assert_eq!(summary.steps[2].reason.as_deref(), why);
}

#[test]
fn pooled_finish_running_withdraws_waiting_long_step_and_skips_long_barrier() {
    use StepStatus::{Fail, NotRun, Pass};
    let host = crate::driver::admission::Host::new(2 << 30, 32, true);
    let mut build = pooled_build(
        &host,
        &[
            ("busy", 1, Some("a")),
            ("fail", 1, Some("b")),
            ("long", 1, Some("c")),
            ("barrier", 1, Some("d")),
            ("short", 1, Some("e")),
        ],
    );
    // An unaudited long step after `long` must not act as a barrier once left out.
    build.recipe.steps[3].parallel_safe = false;
    build.opts.keep_going = true;
    build.opts.after_failure = Some(FailureSource::fixed(AfterFailure::FinishRunning, 5));
    build.opts.step_usual_ms = BTreeMap::from([
        ("busy".into(), 26 * MIN_MS),
        ("long".into(), 26 * MIN_MS),
        ("barrier".into(), 26 * MIN_MS),
        ("short".into(), MIN_MS),
    ]);

    let busy_started = Gate::new();
    let short_ran = Gate::new();
    let fail_attempts = AtomicUsize::new(0);
    let exec = Script(|step: &StepSpec, _: &Path, cancel: &Cancel| {
        match step.name.as_str() {
            "busy" => {
                busy_started.open();
                // Released only after `short` runs, proving `long` was withdrawn and `barrier`
                // did not hold `short` back.
                short_ran.wait();
                assert!(!cancel.is_cancelled());
                pass()
            }
            "fail" => {
                if fail_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    busy_started.wait();
                    // Wait until `long` has actually queued in the pool behind `busy` + `fail`.
                    host.wait_for_queued();
                }
                fail()
            }
            "short" => {
                short_ran.open();
                pass()
            }
            other => panic!("step {other} should not have started after failure"),
        }
    });
    let summary = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(summary.status, BuildStatus::Fail);
    assert_eq!(statuses(&summary), [Pass, Fail, NotRun, NotRun, Pass]);
    let why = Some("not run: fail failed before it");
    for index in [2, 3] {
        assert_eq!(summary.steps[index].reason.as_deref(), why);
    }
    // The pool has no lingering waiter from `long`.
    assert!(host.build().client(|| {}).take(2 << 30, false).is_some());
}

#[test]
fn live_policy_change_takes_effect_for_waiting_steps() {
    use StepStatus::{Fail, NotRun, Pass};
    let live = Arc::new(Mutex::new(FailurePolicy {
        mode: AfterFailure::GoOn,
        minutes: 5,
    }));
    let read = live.clone();
    let mut build = parallel_build(&["fail", "long", "short"]);
    build.opts.after_failure = Some(FailureSource::live(move || *read.lock().unwrap()));
    let usual = BTreeMap::from([("long".into(), 20 * MIN_MS), ("short".into(), MIN_MS)]);
    build.opts.step_usual_ms = usual;

    let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
        if step.name == "fail" {
            // Operator switches policy while the step is running.
            live.lock().unwrap().mode = AfterFailure::FinishRunning;
            fail()
        } else {
            pass()
        }
    });
    let summary = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(summary.status, BuildStatus::Fail);
    assert_eq!(statuses(&summary), [Fail, NotRun, Pass]);
    let why = Some("not run: fail failed before it");
    assert_eq!(summary.steps[1].reason.as_deref(), why);
}

#[test]
fn custom_run_without_keep_going_obeys_after_failure_modes() {
    use StepStatus::{Fail, NotRun, Pass};
    for (mode, want) in [
        (AfterFailure::FinishRunning, [Fail, NotRun, Pass]),
        (AfterFailure::GoOn, [Fail, Pass, Pass]),
        (AfterFailure::Stop, [Fail, NotRun, NotRun]),
    ] {
        let mut build = parallel_build(&["fail", "long", "short"]);
        build.opts.release = false;
        build.opts.keep_going = false;
        build.opts.after_failure = Some(FailureSource::fixed(mode, 5));
        let usual = BTreeMap::from([("long".into(), 20 * MIN_MS), ("short".into(), MIN_MS)]);
        build.opts.step_usual_ms = usual;
        let exec = Script(
            |step: &StepSpec, _: &Path, _: &Cancel| {
                if step.name == "fail" { fail() } else { pass() }
            },
        );
        let summary = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
        assert_eq!(summary.status, BuildStatus::Fail, "{mode}");
        assert_eq!(statuses(&summary), want, "{mode}");
        for st in &summary.steps {
            if st.status == NotRun {
                let why = Some("not run: fail failed before it");
                assert_eq!(st.reason.as_deref(), why, "{mode} {}", st.name);
            }
        }
    }
}

#[test]
fn policy_flip_to_go_on_cannot_bypass_prerequisites_or_barrier() {
    use StepStatus::{Fail, NotRun, Pass};
    use std::sync::atomic::AtomicBool;
    let mut build = Build::new(&[("fail", &[]), ("busy", &[]), ("dep", &["busy"])]);
    build.recipe.steps[0].parallel_safe = true;
    build.recipe.steps[1].parallel_safe = true;
    build.recipe.steps[2].parallel_safe = false;
    build.opts.keep_going = true;
    build.opts.step_usual_ms = BTreeMap::from([("dep".into(), 20 * MIN_MS)]);

    let busy_started = Gate::new();
    let release_busy = Gate::new();
    let busy_done = AtomicBool::new(false);
    let fail_attempts = AtomicUsize::new(0);
    // Flip from FinishRunning to GoOn after the first policy read following `fail`'s
    // completion, exercising the window between readiness/barrier checks and preparation.
    let armed = Arc::new(AtomicBool::new(false));
    let armed_read = armed.clone();
    let flipped = AtomicBool::new(false);
    build.opts.after_failure = Some(FailureSource::live(move || {
        let mode = if armed_read.load(Ordering::SeqCst) && flipped.swap(true, Ordering::SeqCst) {
            AfterFailure::GoOn
        } else {
            AfterFailure::FinishRunning
        };
        FailurePolicy { mode, minutes: 5 }
    }));

    let exec = Script(
        |step: &StepSpec, _: &Path, _: &Cancel| match step.name.as_str() {
            "busy" => {
                busy_started.open();
                release_busy.wait();
                busy_done.store(true, Ordering::SeqCst);
                pass()
            }
            "fail" => {
                if fail_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    busy_started.wait();
                }
                fail()
            }
            "dep" => {
                assert!(
                    busy_done.load(Ordering::SeqCst),
                    "dependent step launched while its prerequisite was still running"
                );
                pass()
            }
            other => panic!("unexpected step {other}"),
        },
    );
    let summary = build
        .run::<2>(&exec, &Cancel::default(), |s| {
            if s.steps
                .iter()
                .any(|st| st.name == "fail" && st.status == Fail)
            {
                armed.store(true, Ordering::SeqCst);
            }
            if s.steps
                .iter()
                .any(|st| st.name == "dep" && st.status == NotRun)
            {
                release_busy.open();
            }
        })
        .summary;
    assert_eq!(summary.status, BuildStatus::Fail);
    assert_eq!(statuses(&summary), [Fail, Pass, NotRun]);
}

#[test]
fn completed_passing_step_updates_step_times_before_siblings_finish() {
    use StepStatus::Pass;
    use std::time::Duration;
    let mut build = parallel_build(&["quick", "busy"]);
    build.opts.times = 1;
    let shared = Arc::new(Mutex::new(crate::driver::times::StepTimes::default()));
    build.opts.step_times = Some(shared.clone());
    build.opts.time_scope = "demo/compiler".into();

    let busy_started = Gate::new();
    let quick_done = Gate::new();
    let seen_before_finish = Mutex::new(None);
    let exec = Script(
        |step: &StepSpec, _: &Path, _: &Cancel| match step.name.as_str() {
            "busy" => {
                busy_started.open();
                quick_done.wait();
                let ms = shared.lock().unwrap().usual_ms("demo/compiler", "quick");
                *seen_before_finish.lock().unwrap() = ms;
                pass()
            }
            "quick" => {
                busy_started.wait();
                StepRun {
                    exit: Some(0),
                    wall: Duration::from_secs(42),
                    ..Default::default()
                }
            }
            other => panic!("unexpected step {other}"),
        },
    );
    let summary = build
        .run::<2>(&exec, &Cancel::default(), |s| {
            if s.steps
                .iter()
                .any(|st| st.name == "quick" && st.status == Pass)
            {
                quick_done.open();
            }
        })
        .summary;
    assert_eq!(summary.status, BuildStatus::Pass);
    assert_eq!(*seen_before_finish.lock().unwrap(), Some(42_000));
}
