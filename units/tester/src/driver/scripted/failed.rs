//! What the result of a failed step says of its tests and its output (hgl-ai#4205).
use super::*;
use crate::config::Failed;

/// The result of a step that prints `log` and exits 101, by a recipe that says nothing of
/// its output.
fn result(log: &[u8], failed: Failed) -> Summary {
    let mut build = Build::new(&[("suite", &[])]);
    build.opts.failed = failed;
    let exec = Script(|_: &StepSpec, path: &Path, _: &Cancel| {
        std::fs::write(path, log).unwrap();
        exited(101)
    });
    build.run::<1>(&exec, &Cancel::default(), |_| {}).summary
}

fn exited(code: i32) -> StepRun {
    StepRun {
        exit: Some(code),
        ..Default::default()
    }
}

/// The line that closes the output of a test that gives no reason.
fn closing(before: usize, part: std::ops::Range<usize>) -> String {
    format!(
        "[no reason found; lines before these {before}; parser 1; left out: warnings 0; \
         output: `hgl-ai test log RUN --step suite --bytes {}-{}`]",
        part.start, part.end
    )
}

type Counts = (u64, u64, u64);

/// The counts, and each failed test's name with what is shown of it.
fn told(s: &Summary) -> (Counts, Vec<(&str, &str)>) {
    let t = &s.tests;
    let failures = t.failures.iter();
    (
        (t.passed, t.failed, t.skipped),
        failures
            .map(|f| (f.name.as_str(), f.message.as_str()))
            .collect(),
    )
}

#[test]
fn a_failed_step_names_its_tests_whatever_tool_wrote_the_log() {
    let cargo = include_bytes!("../../../tests/fixtures/cargo-test-rust-1.98.txt");
    let s = result(cargo, Failed::default());
    let (counts, tests) = told(&s);
    assert_eq!((counts, tests.len()), ((1, 1, 0), 1));
    assert!(tests[0].0.starts_with("tests::checks_math"));
    assert!(tests[0].1.contains("\nsetup line before assertion\n"));
    assert!(
        tests[0]
            .1
            .contains("\n  left: 41\n right: 42\nnote: run with")
    );

    let ctest = include_bytes!("../../../tests/fixtures/ctest-mixed.txt");
    let s = result(ctest, Failed::default());
    let (counts, tests) = told(&s);
    assert_eq!((counts, tests.len()), ((4, 1, 0), 1));
    assert!(tests[0].0.starts_with("std operators: structural REF"));
    assert!(
        tests[0]
            .1
            .contains("/test_std_operators.cpp:5358: FAILED:\nexplicitly with message:\n")
    );
    assert!(
        tests[0]
            .1
            .contains("\nassertions: 4 | 3 passed | 1 failed\n[reasons 1, shown 1;")
    );

    let pytest = include_bytes!("../../../tests/fixtures/pytest.txt");
    let s = result(pytest, Failed::default());
    let (counts, tests) = told(&s);
    assert_eq!((counts, tests.len()), ((1, 3, 1), 3));
    assert_eq!(tests[0].0, "test_demo.py::test_sums");
    assert!(
        tests[0]
            .1
            .starts_with("assert [1, 2] == [1, 3]\nE       assert")
    );
    assert!(
        tests[0]
            .1
            .contains("\na printed line\n[reasons 1, shown 1;")
    );
    assert!(
        tests[0]
            .1
            .contains("; output: `hgl-ai test log RUN --step suite --bytes ")
    );
    assert_eq!(s.steps[0].exit, Some(101));
}

#[test]
fn a_step_of_unknown_output_shows_its_last_lines_and_counts_as_a_failure() {
    let two = Failed {
        failed_lines: 2,
        ..Default::default()
    };
    let log = b"one\ntwo\n\x1b[31mthree\x1b[0m\r\nfour \"4\"\n\n";
    let s = result(log, two);
    let why = "exit 101; its output names no failed test";
    let shown = format!("{why}\nthree\nfour \"4\"\n{}", closing(2, 0..log.len()));
    assert_eq!(told(&s), ((0, 1, 0), vec![("suite", shown.as_str())]));
    let f = &s.tests.failures[0];
    assert_eq!((f.start, f.end), (0, log.len() as u64));

    // Without any output too, and where every named test passed.
    assert_eq!(told(&result(b"", two)), ((0, 1, 0), vec![("suite", why)]));
    let s = result(b"test a ... ok\nkilled\n", two);
    let shown = format!("{why}\ntest a ... ok\nkilled\n{}", closing(0, 0..21));
    assert_eq!(told(&s), ((0, 1, 0), vec![("suite", shown.as_str())]));
}

#[test]
fn the_settings_bound_the_tests_the_lines_and_their_length() {
    let mut log = String::new();
    for n in 1..=3 {
        log.push_str(&format!("test t{n} ... FAILED\n"));
    }
    for n in 1..=3 {
        let long = "é".repeat(60);
        log.push_str(&format!("---- t{n} stdout ----\nfirst\nsecond\n{long}\n\n"));
    }
    let s = result(
        log.as_bytes(),
        Failed {
            failed_tests: 2,
            failed_lines: 2,
            failed_line_bytes: 40,
        },
    );
    let (counts, tests) = told(&s);
    assert_eq!(counts, (0, 3, 0));
    let cut = format!("{}…", "é".repeat(18));
    let shown = |n: usize| {
        let part = s.tests.failures[n].start as usize..s.tests.failures[n].end as usize;
        format!("first\nsecond\n{cut}\n{}", closing(2, part))
    };
    // The third is named, and has no output.
    let want = [("t1", &*shown(0)), ("t2", &shown(1)), ("t3", "first")];
    assert_eq!(tests, want);
}

#[test]
fn what_a_failed_test_printed_is_masked_as_a_log_reply_is() {
    let key = "PRIVATE KEY-----";
    let log = format!(
        "test a ... FAILED\n---- a stdout ----\npassword=hunter2 b\n\
         -----BEGIN {key}\nsecret1\nsecret2\nsecret3\n-----END {key}\nlast\n"
    );
    // The key starts above the lines that are shown.
    for failed_lines in [3, 40] {
        let limits = Failed {
            failed_lines,
            ..Default::default()
        };
        let s = result(log.as_bytes(), limits);
        let shown = &s.tests.failures[0].message;
        assert!(shown.contains("\nlast\n[no reason") && shown.contains("[redacted]"));
        assert!(!shown.contains("secret") && !shown.contains("hunter2"));
        let shared = crate::summary::bounded(&s);
        assert_eq!(shared.tests.failures[0].message, *shown);
    }
}

#[test]
fn every_repetition_and_every_failed_step_has_its_failures() {
    let mut build = Build::new(&[("suite", &[])]);
    build.opts.times = 3;
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let exec = Script(|_: &StepSpec, log: &Path, _: &Cancel| {
        let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let word = ["FAILED", "ok", "FAILED"][n];
        std::fs::write(log, format!("test a ... {word}\n")).unwrap();
        exited(if n == 1 { 0 } else { 101 })
    });
    let s = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    let (counts, tests) = told(&s);
    assert_eq!((counts, tests.len()), ((1, 2, 0), 2));

    use std::sync::atomic::{AtomicUsize, Ordering};
    for parser in ["", "parser='cargo'\n"] {
        let recipe = Recipe::parse(&format!(
            "repo='fixture'\n[[step]]\nname='suite'\nrun='suite'\n{parser}"
        ))
        .unwrap();
        for (logs, names, tails) in [
            (
                ["test a ... FAILED", "test b ... FAILED\n"],
                ["a", "b"],
                ["test a ... FAILED", "test b ... FAILED"],
            ),
            (
                [
                    "test a ... FAILED\n---- a stdout ----\nfirst output",
                    "test a ... FAILED\n---- a stdout ----\nsecond output\n",
                ],
                ["a", "a"],
                ["first output", "second output"],
            ),
        ] {
            let mut build = Build::from_recipe(recipe.clone());
            build.opts.times = 2;
            let calls = AtomicUsize::new(0);
            let exec = Script(|_: &StepSpec, log: &Path, _: &Cancel| {
                std::fs::write(log, logs[calls.fetch_add(1, Ordering::SeqCst)]).unwrap();
                exited(101)
            });
            let s = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
            assert_eq!(s.tests.failed, 2);
            assert_eq!(s.tests.failures.len(), 2);
            let joined = std::fs::read_to_string(build.opts.log_dir.join("suite.log")).unwrap();
            assert_eq!(joined, logs.concat());
            let mut offset = 0;
            for (i, f) in s.tests.failures.iter().enumerate() {
                assert_eq!(f.name, names[i]);
                assert!(
                    f.message.contains(&format!("{}\n[no reason", tails[i])),
                    "{}",
                    f.message
                );
                let expected = if tails[i].starts_with("test ") {
                    tails[i]
                } else {
                    logs[i].split_once('\n').unwrap().1.trim_end()
                };
                let start = offset + logs[i].find(expected).unwrap();
                assert_eq!(
                    f.start as usize..f.end as usize,
                    start..start + expected.len()
                );
                assert_eq!(&joined[f.start as usize..f.end as usize], expected);
                offset += logs[i].len();
            }
        }
    }

    // Many failures in the first step do not hide those of the second.
    let mut build = Build::new(&[("many", &[]), ("one", &[])]);
    build.opts.keep_going = true;
    let exec = Script(|spec: &StepSpec, log: &Path, _: &Cancel| {
        let tests = if spec.name == "many" { 250 } else { 1 };
        let lines = (0..tests).map(|n| format!("test t{n} ... FAILED\n"));
        std::fs::write(log, lines.collect::<String>()).unwrap();
        exited(101)
    });
    let s = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
    let shared = crate::summary::bounded(&s);
    assert_eq!(shared.tests.failed, 251);
    let of = |step: &str| {
        let rows = shared.tests.failures.iter();
        rows.filter(|f| f.step == step).count()
    };
    assert_eq!((of("many"), of("one")), (20, 1));
}

/// hgl-ai#4213: nobody was told, and the run was asked for again and again.
#[test]
fn a_step_that_names_what_the_pack_lacks_fails_at_the_first_try() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let why = "test command could not start: tests/gone of `run` is missing";
    for (absent, times) in [(true, 1), (true, 3), (false, 1)] {
        let mut build = Build::new(&[("suite", &[])]);
        build.opts.times = times;
        let calls = AtomicUsize::new(0);
        let exec = Script(|_: &StepSpec, _: &Path, _: &Cancel| {
            calls.fetch_add(1, Ordering::SeqCst);
            StepRun {
                error: Some(why.into()),
                absent,
                ..Default::default()
            }
        });
        let s = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
        assert_eq!(calls.into_inner(), 1);
        assert_eq!(s.steps[0].reason.as_deref(), Some(why));
        // Where the pack has it, the host is at fault, and nothing was judged.
        let (status, step, failed) = match absent {
            true => (BuildStatus::Fail, StepStatus::Fail, 1),
            false => (BuildStatus::NotRun, StepStatus::NotRun, 0),
        };
        assert_eq!((s.status, statuses(&s)), (status, vec![step]));
        assert_eq!(s.tests.failed, failed);
        assert!(
            !absent || told(&s).1[0].1.starts_with(why),
            "{:?}",
            told(&s)
        );
    }
}
