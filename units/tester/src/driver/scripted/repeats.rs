//! A failed repetition is the result, whatever a later one could not show.
use super::*;

/// Runs `second` after a first repetition that fails with 101.
fn after_a_failure(second: impl Fn(&Path) -> StepRun + Send + Sync) -> (Summary, usize) {
    let mut build = Build::new(&[("suite", &[])]);
    build.opts.times = 3;
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let exec = Script(|_: &StepSpec, log: &Path, _: &Cancel| {
        if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            std::fs::write(log, "broken\n").unwrap();
            return StepRun {
                exit: Some(101),
                ..Default::default()
            };
        }
        second(log)
    });
    let s = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    (s, calls.into_inner())
}

#[track_caller]
fn failed(s: &Summary) {
    assert_eq!(s.status, BuildStatus::Fail);
    let row = &s.steps[0];
    assert_eq!((row.status, row.exit), (StepStatus::Fail, Some(101)));
    assert_eq!(row.reason, None);
}

#[test]
fn cut_output_after_a_failure_ends_the_run_failed() {
    let (s, calls) = after_a_failure(|log| {
        std::fs::write(log, "some\n").unwrap();
        StepRun {
            output_incomplete: true,
            ..pass()
        }
    });
    failed(&s);
    // The inconclusive repetition still stops the ones after it.
    assert_eq!(calls, 2);
}

#[test]
fn an_unsaved_log_after_a_failure_ends_the_run_failed() {
    let (s, _) = after_a_failure(|log| {
        std::fs::remove_file(log).unwrap();
        pass()
    });
    failed(&s);
}

#[test]
fn an_unsaved_log_after_passes_judges_nothing() {
    let mut build = Build::new(&[("suite", &[])]);
    build.opts.times = 2;
    let exec = Script(|_: &StepSpec, log: &Path, _: &Cancel| {
        // Written once and then taken away, so that nothing can be joined.
        if std::fs::remove_file(log).is_err() {
            std::fs::write(log, "fine\n").unwrap();
        }
        pass()
    });
    let s = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(s.status, BuildStatus::NotRun);
    let reason = s.steps[0].reason.as_deref().unwrap();
    assert!(
        reason.starts_with("saving repeated test output"),
        "{reason}"
    );
}
