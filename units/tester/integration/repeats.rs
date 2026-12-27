//! Each requested repetition is judged by the reports it wrote itself.
use super::*;

fn recipe(parser: &str) -> Recipe {
    Recipe::parse(&format!(
        "repo='fixture'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='{parser}'\nartifacts=['report.xml']"
    ))
    .unwrap()
}

const XML: &str = r#"<testsuite><testcase name="case"/></testsuite>"#;

fn run(parser: &str, script: &str) -> (tempfile::TempDir, Completion) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let budget = crate::exec::launch::PIPED_LOG_BYTES;
    let done = packed_completion(root, &recipe(parser), script, 3, budget);
    (dir, done)
}

/// The fixed time stands in for repetitions that end within one clock tick.
#[test]
fn identical_reports_of_fast_repetitions_each_count() {
    for parser in ["junit", "catch2"] {
        let script =
            format!("#!/bin/sh\necho '{XML}' >report.xml\ntouch -t 200001010000 report.xml\n");
        let (dir, done) = run(parser, &script);
        assert_eq!(done.summary.status, StepStatus::Pass, "{parser}");
        assert_eq!(done.parsed.tests.len(), 3, "{parser}");
        assert_eq!(done.summary.artifacts.len(), 3);
        for path in &done.summary.artifacts {
            let copy = std::fs::read_to_string(dir.path().join(path)).unwrap();
            assert_eq!(copy.trim(), XML);
        }
    }
}

/// A report that a prerequisite left behind belongs to no repetition.
#[test]
fn an_inherited_report_is_counted_in_no_repetition() {
    for parser in ["junit", "catch2"] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("pack")).unwrap();
        let seed = r#"<testsuite><testcase name="seed"/></testsuite>"#;
        std::fs::write(root.join("pack/seed.xml"), seed).unwrap();
        let mut recipe = recipe(parser);
        recipe.steps[0].artifacts = vec!["*.xml".into()];
        let script = format!("#!/bin/sh\ntest -f seed.xml || exit 9\necho '{XML}' >result.xml\n");
        let budget = crate::exec::launch::PIPED_LOG_BYTES;
        let done = packed_completion(root, &recipe, &script, 3, budget);
        assert_eq!(done.summary.status, StepStatus::Pass, "{parser}");
        assert_eq!(done.summary.artifacts.len(), 3);
        let names: Vec<_> = done.parsed.tests.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["case"; 3], "{parser}");
    }
}

/// Neither the length nor the time tells that the program wrote the report again.
#[test]
fn an_inherited_report_written_again_in_place_is_judged() {
    let seed = r#"<testsuite><testcase name="case"><skipped/></testcase></testsuite>"#;
    let fail = seed.replace("skipped", "failure");
    for (now, status) in [(seed, StepStatus::Pass), (&fail, StepStatus::Fail)] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("pack")).unwrap();
        let report = root.join("pack/report.xml");
        std::fs::write(&report, seed).unwrap();
        let old = std::fs::FileTimes::new().set_modified(std::time::UNIX_EPOCH);
        let file = std::fs::File::options().write(true).open(&report).unwrap();
        file.set_times(old).unwrap();
        // The output alone would pass each repetition.
        let script = format!(
            "#!/bin/sh\nprintf %s '{now}' >report.xml\nTZ=UTC touch -t 197001010000 report.xml\necho '{XML}'\n"
        );
        let budget = crate::exec::launch::PIPED_LOG_BYTES;
        let done = packed_completion(root, &recipe("junit"), &script, 2, budget);
        assert_eq!(done.summary.status, status, "{now}");
    }
}

#[test]
fn a_repetition_without_a_report_is_not_a_pass() {
    for parser in ["junit", "catch2"] {
        let script = format!("#!/bin/sh\nmkdir $MARK || exit 0\necho '{XML}' >report.xml\n");
        let (_dir, done) = run(parser, &script);
        assert_eq!(done.summary.status, StepStatus::NotRun, "{parser}");
        assert_eq!(
            done.summary.reason.as_deref(),
            Some("incomplete XML reports for verdict")
        );
        assert_eq!(done.parsed.tests.len(), 1);
    }
}

#[test]
fn an_incomplete_report_after_a_failure_ends_the_run_failed() {
    let script = "#!/bin/sh
if mkdir $MARK; then
    echo '<testsuite><testcase name=\"case\"><failure/></testcase></testsuite>' >report.xml
    exit 7
fi
echo '<testsuite>' >report.xml
";
    let (_dir, done) = run("junit", script);
    assert_eq!(done.summary.status, StepStatus::Fail);
    assert_eq!(done.summary.exit, Some(7));
    assert_eq!(done.parsed.tests.len(), 1);
}

#[test]
fn a_missing_report_after_an_inline_failure_ends_the_run_failed() {
    let script = "#!/bin/sh
mkdir $MARK || exit 0
echo '<testsuite><testcase name=\"case\"><failure/></testcase></testsuite>'
exit 1
";
    let (_dir, done) = run("junit", script);
    assert_eq!(done.summary.status, StepStatus::Fail);
    assert_eq!(done.summary.exit, Some(1));
    assert_eq!(done.summary.reason, None);
    // The repetition without evidence still ends the run.
    assert_eq!(done.parsed.tests.len(), 1);
}

const INCOMPLETE: &str = "incomplete XML reports for verdict";

/// `script` for `times` repetitions of a step that a run selected.
fn selected(parser: &str, script: &str, times: u32) -> (tempfile::TempDir, Completion) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let budget = crate::exec::launch::PIPED_LOG_BYTES;
    let only = Some(vec!["suite".to_owned()]);
    let done = packed_selected(root, &recipe(parser), script, times, budget, only);
    (dir, done)
}

/// hgl-ai#3184: what the first repetition did not write, a later one did.
#[test]
fn a_first_repetition_without_a_report_that_a_later_one_wrote_is_not_a_pass() {
    for parser in ["junit", "catch2"] {
        let script = format!("#!/bin/sh\nmkdir $MARK && exit 0\necho '{XML}' >report.xml\n");
        let (_dir, done) = run(parser, &script);
        assert_eq!(done.summary.status, StepStatus::NotRun, "{parser}");
        assert_eq!(done.summary.reason.as_deref(), Some(INCOMPLETE));
        assert_eq!(done.parsed.tests.len(), 2);
    }
}

/// hgl-ai#3184: a selected step gets a pass for an attempt that shows no test. An
/// attempt that is not a pass adds none, in either order.
#[test]
fn a_repetition_that_is_not_a_pass_adds_no_pass_to_a_selected_step() {
    for parser in ["junit", "catch2"] {
        for (name, silent) in [("first", "&& exit 0"), ("last", "|| exit 0")] {
            let script = format!("#!/bin/sh\nmkdir $MARK {silent}\necho '{XML}' >report.xml\n");
            let (_dir, done) = selected(parser, &script, 2);
            assert_eq!(done.summary.status, StepStatus::NotRun, "{parser} {name}");
            assert_eq!(done.summary.reason.as_deref(), Some(INCOMPLETE));
            assert_eq!(done.parsed.tests.len(), 1, "{parser} {name}");
            assert_eq!(done.parsed.unnamed, (0, 0, 0), "{parser} {name}");
        }
        // Where no repetition has a report, each is a pass as before.
        let (_dir, done) = selected(parser, "#!/bin/sh\nexit 0\n", 2);
        assert_eq!(done.summary.status, StepStatus::Pass, "{parser}");
        assert_eq!(done.parsed.unnamed, (2, 0, 0), "{parser}");
    }
}

/// `first` and then `second` as the output of two repetitions of a step.
fn repeated_output(parser: &str, first: &str, second: &str) -> Completion {
    let script = format!("#!/bin/sh\nif mkdir $MARK 2>/dev/null; then\n{first}else\n{second}fi\n");
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let budget = crate::exec::launch::PIPED_LOG_BYTES;
    packed_completion(root, &recipe(parser), &script, 2, budget)
}

/// hgl-ai#3184: each standalone suite of the log is a report, beside the saved files.
#[test]
fn each_inline_suite_counts_as_a_report_of_its_own() {
    let suite = |name: &str| format!(r#"echo '<testsuite><testcase name="{name}"/></testsuite>'"#);
    let (a, b) = (suite("a"), suite("b"));
    let (one, two) = (format!("{a}\n"), format!("{a}\n{b}\n"));
    let saved = format!("echo '{XML}' >report.xml\n");
    for parser in ["junit", "catch2"] {
        for (first, second) in [
            (&two, &one),
            (&one, &two),
            (&format!("{saved}{two}"), &format!("{saved}{one}")),
        ] {
            let done = repeated_output(parser, first, second);
            assert_eq!(done.summary.status, StepStatus::NotRun, "{parser}: {first}");
            assert_eq!(done.summary.reason.as_deref(), Some(INCOMPLETE));
        }
        // The same suites in each repetition are all there is to ask.
        let done = repeated_output(parser, &two, &two);
        assert_eq!(done.summary.status, StepStatus::Pass, "{parser}");
        assert_eq!(done.parsed.tests.len(), 4, "{parser}");
    }
}
