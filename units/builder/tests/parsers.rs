#![cfg(unix)]

//! Every parser against a small real-looking sample (`tests/fixtures/`).

use std::path::Path;

use hgl_ai_builder::parse::{Outcome, Parsed, Reports, parse};
use hgl_ai_builder::recipe::{ParserKind, Patterns};
use hgl_ai_builder::summary::Collect;

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!("{}/tests/fixtures/{name}", ".")).unwrap()
}

fn run(kind: ParserKind, name: &str) -> (Parsed, Vec<u8>) {
    let log = fixture(name);
    let p = parse(kind, &log, None, &Reports { files: vec![] });
    (p, log)
}

fn at(log: &[u8], start: u64, end: u64) -> String {
    String::from_utf8_lossy(&log[start as usize..end as usize]).into_owned()
}

#[test]
fn cargo_diagnostics() {
    let (p, log) = run(ParserKind::Cargo, "cargo-clippy.jsonl");
    let e: Vec<_> = p
        .errors
        .iter()
        .map(|e| {
            (
                e.file.as_deref(),
                e.line,
                e.col,
                e.code.as_deref(),
                e.message.as_str(),
            )
        })
        .collect();
    assert_eq!(
        e,
        [
            (
                Some("src/lib.rs"),
                Some(8),
                Some(5),
                Some("E0308"),
                "mismatched types"
            ),
            (
                Some("src/lib.rs"),
                Some(12),
                Some(12),
                Some("clippy::if_same_then_else"),
                "this `if` has identical blocks"
            ),
        ],
        "the primary span, no echo of the count, no `could not compile`"
    );
    assert_eq!(p.warnings.len(), 1, "the lib and test copies fold");
    assert_eq!(p.warnings[0].count, 2);
    assert_eq!(p.warnings[0].kind(), "unused_variables");
    assert!(at(&log, p.errors[0].start, p.errors[0].end).contains("\"E0308\""));
    assert_eq!(p.cache, Some("partial"));
}

#[test]
fn cargo_tests() {
    let (p, log) = run(ParserKind::Cargo, "cargo-test.txt");
    let names: Vec<_> = p
        .tests
        .iter()
        .map(|t| (t.name.as_str(), t.outcome))
        .collect();
    assert_eq!(
        names,
        [
            ("tests::adds", Outcome::Pass),
            ("tests::subtracts", Outcome::Fail),
            ("tests::divides", Outcome::Fail),
            ("tests::slow", Outcome::Skip),
            ("tests::parses", Outcome::Pass),
        ]
    );
    let sub = &p.tests[1];
    assert_eq!(
        sub.message,
        "assertion `left == right` failed\n  left: 1\n right: 2\nat src/lib.rs:21:9"
    );
    assert!(at(&log, sub.start, sub.end).starts_with("---- tests::subtracts stdout ----"));
    assert_eq!(
        p.tests[2].message,
        "attempt to divide by zero\nat src/lib.rs:30:5"
    );
    assert!(p.errors.is_empty(), "{:?}", p.errors);
    assert_eq!(p.cache, Some("hit"));
}

/// The same test name in two binaries is two tests (`--no-fail-fast`); a pass in one
/// does not hide the failure in the other.
#[test]
fn cargo_tests_in_two_binaries() {
    let (p, _) = run(ParserKind::Cargo, "cargo-test-two-binaries.txt");
    let t: Vec<_> = p
        .tests
        .iter()
        .map(|t| (t.name.as_str(), t.group.as_deref(), t.outcome))
        .collect();
    assert_eq!(
        t,
        [
            (
                "tests::same",
                Some("unittests src/lib.rs in demo"),
                Outcome::Pass
            ),
            (
                "tests::same",
                Some("unittests src/lib.rs in demo_cli"),
                Outcome::Fail
            ),
            (
                "src/lib.rs - same (line 3)",
                Some("doc-tests demo"),
                Outcome::Pass
            ),
        ]
    );
    assert_eq!(
        p.tests[1].message,
        "the cli's own copy fails\nat cli/src/lib.rs:9:9"
    );
}

/// Rust 1.89 and later print the thread id: `thread 'name' (1234) panicked at ...`
/// (output of the workspace's own toolchain).
#[test]
fn cargo_tests_with_thread_ids() {
    let (p, _) = run(ParserKind::Cargo, "cargo-test-rust-1.98.txt");
    let failed: Vec<_> = p
        .tests
        .iter()
        .filter(|t| t.outcome == Outcome::Fail)
        .collect();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].name, "tests::checks_math");
    assert_eq!(
        failed[0].message,
        "assertion `left == right` failed\n  left: 41\n right: 42\nat src/lib.rs:11:9"
    );
}

/// hgl-ai#3028: libtest marks the result line of a `#[should_panic]` test, not the
/// heading of its details. Captured from Rust 1.98.1.
#[test]
fn a_should_panic_failure_keeps_its_message() {
    let (p, log) = run(ParserKind::Cargo, "cargo-test-should-panic.txt");
    let failed: Vec<_> = p
        .tests
        .iter()
        .filter(|t| t.outcome == Outcome::Fail)
        .map(|t| (t.name.as_str(), t.message.lines().next().unwrap_or("")))
        .collect();
    assert_eq!(
        failed,
        [
            (
                "no_panic - should panic",
                "note: test did not panic as expected at t.rs:3:4"
            ),
            ("wrong_text - should panic", "division by zero"),
        ]
    );
    let wrong = p
        .tests
        .iter()
        .find(|t| t.name.starts_with("wrong"))
        .unwrap();
    assert!(wrong.message.ends_with("at t.rs:9:5"), "{}", wrong.message);
    assert!(at(&log, wrong.start, wrong.end).starts_with("---- wrong_text stdout ----"));
}

/// hgl-ai#3028: one log holds the reports of two Catch2 programs.
#[test]
fn catch2_programs_keep_their_own_test_of_one_name() {
    let report = |program: &str, result: &str| {
        format!(
            "<?xml version=\"1.0\"?>\n<testsuites><testsuite name=\"{program}\">\
             <testcase classname=\"{program}.global\" name=\"basic\" status=\"run\">{result}</testcase>\
             </testsuite></testsuites>\n"
        )
    };
    let failure = "<failure message=\"1 == 2\" type=\"REQUIRE\"/>";
    let log = report("first_tests", failure) + &report("second_tests", "");
    let p = parse(
        ParserKind::Catch2,
        log.as_bytes(),
        None,
        &Reports { files: vec![] },
    );
    let tests: Vec<_> = p
        .tests
        .iter()
        .map(|t| (t.name.as_str(), t.group.as_deref(), t.outcome))
        .collect();
    assert_eq!(
        tests,
        [
            ("basic", Some("first_tests"), Outcome::Fail),
            ("basic", Some("second_tests"), Outcome::Pass),
        ]
    );
}

/// A test case with two failures keeps the first one's message.
#[test]
fn junit_two_failures_in_one_case() {
    let (p, _) = run(ParserKind::Junit, "gtest-two-failures.xml");
    assert_eq!(p.tests.len(), 1);
    assert_eq!(p.tests[0].outcome, Outcome::Fail);
    assert!(
        p.tests[0]
            .message
            .starts_with("/work/src/tests/clock.cpp:40\nExpected equality"),
        "{:?}",
        p.tests[0].message
    );
}

#[test]
fn gcc() {
    let (p, log) = run(ParserKind::Gcc, "gcc.txt");
    let e: Vec<_> = p
        .errors
        .iter()
        .map(|e| (e.file.as_deref(), e.line, e.code.as_deref(), e.count))
        .collect();
    assert_eq!(
        e,
        [
            (
                Some("/work/src/runtime/cpp/include/hglrt/values.h"),
                Some(42),
                None,
                2
            ),
            (
                Some("/work/src/runtime/cpp/src/text.cpp"),
                Some(9),
                Some("-Werror=format"),
                1
            ),
            (Some("main.cpp"), None, Some("ld"), 1),
            (None, None, Some("collect2"), 1),
        ]
    );
    assert_eq!(
        p.errors[0].message,
        "'widht' was not declared in this scope; did you mean 'width'?"
    );
    assert!(!at(&log, p.errors[0].start, p.errors[0].end).contains("In file included"));
    assert_eq!(p.warnings.len(), 1);
    assert_eq!(p.warnings[0].kind(), "-Wunused-variable");
    assert_eq!(p.warnings[0].col, Some(9));
}

#[test]
fn clang() {
    let (p, _) = run(ParserKind::Clang, "clang.txt");
    let msgs: Vec<_> = p.errors.iter().map(|e| e.message.as_str()).collect();
    assert_eq!(msgs[0], "'hgraph/types/generated.h' file not found");
    assert_eq!(p.errors[0].code.as_deref(), Some("fatal"));
    assert!(msgs.contains(&"undefined symbols for architecture arm64: _hglrt_start, _hglrt_stop"));
    assert!(msgs.contains(&"symbol(s) not found for architecture arm64"));
    assert!(msgs.iter().any(|m| m.starts_with("linker command failed")));
    let cm = p
        .errors
        .iter()
        .find(|e| e.code.as_deref() == Some("cmake"))
        .unwrap();
    assert_eq!(
        (cm.file.as_deref(), cm.line),
        (Some("CMakeLists.txt"), Some(14))
    );
    assert!(
        cm.message
            .starts_with("Could not find a package configuration file provided by \"hgraph\"")
    );
    assert!(cm.message.contains("hgraph-config.cmake"));
    assert_eq!(p.warnings[0].kind(), "-Wunused-but-set-variable");
}

#[test]
fn msvc() {
    let (p, _) = run(ParserKind::Msvc, "msvc.txt");
    let e: Vec<_> = p
        .errors
        .iter()
        .map(|e| (e.file.as_deref(), e.line, e.col, e.code.as_deref()))
        .collect();
    assert_eq!(
        e,
        [
            (
                Some(r"C:\work\src\runtime\cpp\src\values.cpp"),
                Some(42),
                Some(12),
                Some("C2065")
            ),
            (Some("main.obj"), None, None, Some("LNK2019")),
            (None, None, None, Some("LNK1120")),
        ]
    );
    assert_eq!(p.errors[0].message, "'widht': undeclared identifier");
    assert!(
        p.errors[1].message.ends_with("referenced in function main"),
        "the project suffix is cut"
    );
    let kinds: Vec<_> = p.warnings.iter().map(|w| w.kind()).collect();
    assert_eq!(kinds, ["C4101", "C4996", "D9002"]);
}

#[test]
fn ctest() {
    let (p, log) = run(ParserKind::Ctest, "ctest.txt");
    let t: Vec<_> = p
        .tests
        .iter()
        .map(|t| (t.name.as_str(), t.outcome))
        .collect();
    assert_eq!(
        t,
        [
            ("hglrt_values", Outcome::Pass),
            ("hglrt_scalar", Outcome::Fail),
            ("hglrt_takes_no_stdlib", Outcome::Fail),
            ("hglrt_slow", Outcome::Skip),
        ]
    );
    assert_eq!(
        p.tests[1].message,
        "Failed: /work/src/runtime/cpp/tests/scalar.cpp:88: FAILED:"
    );
    assert!(at(&log, p.tests[1].start, p.tests[1].end).contains("3 == 4"));
    assert_eq!(p.tests[2].message, "Exception: SegFault");
}

/// hgl-ai#861: every name in hgraph's CTest runs has spaces, so taking the name as one
/// word left the rest to the status and counted 760 passing tests as failures. The
/// excerpts are captured from `hgl-ai build 20261203-102040-645a6c` (`test`,
/// `asan-test`), whose summaries say 2,802 and 2,801 passed.
#[test]
fn ctest_names_with_spaces_are_counted_by_their_status() {
    let (test, _) = run(ParserKind::Ctest, "ctest-spaces.txt");
    let (asan, _) = run(ParserKind::Ctest, "ctest-spaces-asan.txt");
    assert_eq!(test.tests.len(), 7, "every captured result line is a test");
    assert_eq!(asan.tests.len(), 4);
    for (step, p) in [("test", &test), ("asan-test", &asan)] {
        let failed: Vec<_> = p
            .tests
            .iter()
            .filter(|t| t.outcome != Outcome::Pass)
            .collect();
        assert!(failed.is_empty(), "{step}: {failed:?}");
    }
    assert!(test.tests.iter().any(|t| t.name
        == "CHECK_OUTPUT also compares against an existing vector"
        && t.outcome == Outcome::Pass));
    assert!(test.tests.iter().any(|t| t.name
        == "type arguments: the more specific carried pattern wins at equal inputs"
        && t.outcome == Outcome::Pass));
    assert!(asan.tests.iter().any(|t| t.name
        == "table type ops: registering operators does not strand a pre-reset override"
        && t.outcome == Outcome::Pass));
}

/// hgl-ai#861: the mixed-result capture (`hgl-ai build 20261203-151509-1cebac`) keeps
/// its one real failure — test #1691 — and none of the passing tests beside it.
#[test]
fn ctest_mixed_result_keeps_the_real_failure() {
    let (p, log) = run(ParserKind::Ctest, "ctest-mixed.txt");
    assert_eq!(p.tests.len(), 5);
    let failed: Vec<_> = p
        .tests
        .iter()
        .filter(|t| t.outcome == Outcome::Fail)
        .collect();
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(
        failed[0].name,
        "std operators: structural REF unbind publishes only previously visible removals"
    );
    assert_eq!(
        failed[0].message,
        "Failed: /work/hgraph/src/tests/cpp/test_std_operators.cpp:5358: FAILED:"
    );
    assert!(
        at(&log, failed[0].start, failed[0].end).contains("expected: [none, none]"),
        "the failing test's output is kept"
    );
    assert!(p.tests.iter().any(|t| t.name
        == "spawn recovery: a configured component that no stage hosts is still reported as not wired"
        && t.outcome == Outcome::Pass));
}

/// hgl-ai#861 review 5977: CTest puts a failure's reason after the status word and a
/// killed test's signal before it; both must keep the test, its name and its count. The
/// last regular-expression failure is split over two lines by CTest itself. Captured
/// from a live ctest 4.2.3 probe (`FAIL_REGULAR_EXPRESSION`, `PASS_REGULAR_EXPRESSION`,
/// SIGQUIT, SIGHUP, timeout).
#[test]
fn ctest_reasons_and_signal_prefixes_keep_their_tests() {
    let (p, _) = run(ParserKind::Ctest, "ctest-reasons.txt");
    let t: Vec<_> = p
        .tests
        .iter()
        .map(|t| (t.name.as_str(), t.outcome))
        .collect();
    assert_eq!(
        t,
        [
            ("a passing test", Outcome::Pass),
            ("fails a regular expression", Outcome::Fail),
            ("lacks the pass regular expression", Outcome::Fail),
            ("killed by SIGQUIT", Outcome::Fail),
            ("killed by SIGHUP", Outcome::Fail),
            ("aborted", Outcome::Fail),
            ("skips itself", Outcome::Skip),
            ("times out", Outcome::Fail),
        ]
    );
    assert_eq!(
        p.tests[1].message,
        "Failed  Error regular expression found in output. Regex=[boom]"
    );
    assert_eq!(
        p.tests[2].message,
        "Failed  Required regular expression not found. Regex=[needle"
    );
    assert_eq!(p.tests[3].message, "SIGQUIT Exception:");
    assert_eq!(p.tests[4].message, "SIGHUP Exception:");
    assert_eq!(p.tests[5].message, "Subprocess aborted Exception:");
    assert_eq!(p.tests[7].message, "Timeout");
}

/// hgl-ai#639: a complete CTest run (captured from ctest 4.2.3 with
/// `--output-on-failure`, so it exits 8) keeps every result, not the first word of its
/// name: single-word and multiword names, punctuation and an ellipsis inside a name,
/// genuine failures with their output, and genuine skips. The native footer says
/// `80% tests passed, 2 tests failed out of 10`; CTest counts a skip as passed in that
/// percentage, so the parsed counts are 6 passed + 2 skipped and 2 failed out of 10,
/// with each byte range on its result line (and a failure's output inside its range).
///
/// The fixture is the captured log with its one host path replaced by `/work/probe`.
#[test]
fn ctest_complete_capture_agrees_with_its_native_total() {
    let (p, log) = run(ParserKind::Ctest, "ctest-complete.txt");
    let t: Vec<_> = p
        .tests
        .iter()
        .map(|t| (t.name.as_str(), t.outcome))
        .collect();
    assert_eq!(
        t,
        [
            ("hglrt_values", Outcome::Pass),
            (
                "CHECK_OUTPUT also compares against an existing vector",
                Outcome::Pass
            ),
            ("hgraph.arrow_dependencies.pyarrow.all", Outcome::Pass),
            (
                "punctuation: [brackets], (parens), semi;colon, quote's, hyphen-ated, 100% & more!",
                Outcome::Pass
            ),
            (
                "spawn recovery: a configured component that no stage hosts is still reported as not wired",
                Outcome::Pass
            ),
            ("ellipsis ... inside a multiword name", Outcome::Pass),
            ("a failing multiword test", Outcome::Fail),
            (
                "another failing test, with punctuation [x] & 100%!",
                Outcome::Fail
            ),
            ("a skipped multiword test", Outcome::Skip),
            ("a skipped test with punctuation: [y]", Outcome::Skip),
        ]
    );
    let text = String::from_utf8_lossy(&log);
    assert!(
        text.contains("80% tests passed, 2 tests failed out of 10"),
        "the fixture carries CTest's native total"
    );
    let count = |o| p.tests.iter().filter(|t| t.outcome == o).count();
    assert_eq!(p.tests.len(), 10, "one result per native test");
    assert_eq!(
        (
            count(Outcome::Pass),
            count(Outcome::Fail),
            count(Outcome::Skip)
        ),
        (6, 2, 2),
        "CTest's percentage counts a skipped test as passed: 6 + 2 of 10"
    );

    // Each range starts on its own result line and names that test; a pass or skip
    // has no output, so its range is exactly the line.
    for (i, test) in p.tests.iter().enumerate() {
        let found = at(&log, test.start, test.end);
        let first = found.lines().next().unwrap_or_default();
        assert!(
            first
                .trim_start()
                .starts_with(&format!("{}/10 Test", i + 1)),
            "{i}: {first:?}"
        );
        assert!(
            first.contains(&format!("#{}: {}", i + 1, test.name)),
            "{i}: {first:?}"
        );
        let status = match test.outcome {
            Outcome::Pass => "Passed",
            Outcome::Fail => "Failed",
            Outcome::Skip => "Skipped",
        };
        assert!(first.contains(status), "{i}: {first:?}");
        if test.outcome != Outcome::Fail {
            assert!(!found.contains('\n'), "{i} has no output: {found:?}");
        }
    }
    for pair in p.tests.windows(2) {
        assert!(
            pair[0].end <= pair[1].start,
            "ranges stay in order: {:?} then {:?}",
            pair[0].end,
            pair[1].start
        );
    }
    // A failure's message is its first telling output line and its range covers every
    // line that output printed before the next test.
    let failed = at(&log, p.tests[6].start, p.tests[6].end);
    assert_eq!(failed.lines().count(), 3, "{failed:?}");
    assert!(failed.trim_end().ends_with("expected: 4"), "{failed:?}");
    assert_eq!(p.tests[6].message, "Failed: assertion failed: 3 == 4");
    let punctuation = at(&log, p.tests[7].start, p.tests[7].end);
    assert_eq!(punctuation.lines().count(), 2, "{punctuation:?}");
    assert!(
        punctuation
            .trim_end()
            .ends_with("output mismatch (2 elements)"),
        "{punctuation:?}"
    );
}

/// hgl-ai#861: collecting the captured steps as the driver does keeps the passing and
/// skipped counts; only the false failures go. `pytest-excerpt.xml` is the first three
/// cases of the wheel-test step's captured pytest.xml report.
#[test]
fn captured_steps_keep_passed_and_skipped_counts() {
    use hgl_ai_builder::build::{BUILD_VERSION, Summary};

    let mut c = Collect::default();
    let (test, _) = run(ParserKind::Ctest, "ctest-spaces.txt");
    let (asan, _) = run(ParserKind::Ctest, "ctest-spaces-asan.txt");
    c.add("test", test);
    c.add("asan-test", asan);
    let xml = fixture("pytest-excerpt.xml");
    let pytest = parse(
        ParserKind::Junit,
        b"",
        None,
        &Reports {
            files: vec![("artifacts/wheel-test/pytest.xml".into(), &xml[..])],
        },
    );
    c.add("wheel-test", pytest);
    let mut s: Summary = serde_json::from_value(serde_json::json!({
        "v": BUILD_VERSION,
        "id": "20261203-102040-645a6c",
        "repo": "hgraph",
        "host": "lab1",
        "platform": "linux",
        "executor": "local",
        "status": "pass",
        "started_at": "now",
        "log_dir": "",
        "steps": [],
    }))
    .unwrap();
    c.fill(&mut s);
    assert_eq!(s.tests.passed, 13, "7 + 4 CTest, 2 pytest");
    assert_eq!(s.tests.failed, 0);
    assert_eq!(s.tests.skipped, 1, "pytest's skip is kept");
    assert!(s.tests.failures.is_empty());
}

#[test]
fn junit_from_reports_and_log() {
    for (file, kind) in [
        ("catch2.xml", ParserKind::Catch2),
        ("gtest.xml", ParserKind::Junit),
    ] {
        let xml = fixture(file);
        // As an artifact.
        let p = parse(
            kind,
            b"unrelated log\n",
            None,
            &Reports {
                files: vec![(format!("artifacts/test/{file}"), &xml)],
            },
        );
        // And inside the log.
        let mut log = b"running tests\n".to_vec();
        log.extend_from_slice(&xml);
        let q = parse(kind, &log, None, &Reports { files: vec![] });
        assert_eq!(p.tests.len(), q.tests.len(), "{file}");
        let failed: Vec<_> = p
            .tests
            .iter()
            .filter(|t| t.outcome == Outcome::Fail)
            .collect();
        assert_eq!(failed.len(), 1, "{file}");
        assert!(failed[0].source.as_deref().unwrap().ends_with(file));
        let skipped = p
            .tests
            .iter()
            .filter(|t| t.outcome == Outcome::Skip)
            .count();
        assert_eq!(skipped, 1, "{file}");
        let seg = at(&xml, failed[0].start, failed[0].end);
        assert!(
            seg.starts_with("<testcase") && seg.ends_with("</testcase>"),
            "{seg}"
        );
        if file == "catch2.xml" {
            assert_eq!(failed[0].name, "division & zero policy");
            assert_eq!(
                failed[0].message,
                "hglrt::div__f64_f64(1.0, 0.0) == 0.0\nat /work/src/runtime/cpp/tests/scalar.cpp:120"
            );
            assert_eq!(p.tests.len(), 4);
        } else {
            assert_eq!(failed[0].name, "Clock.Rewinds");
            assert!(
                failed[0]
                    .message
                    .starts_with("/work/src/tests/clock.cpp:40\nExpected equality")
            );
            assert_eq!(p.tests.len(), 3);
        }
    }
}

/// hgl-ai#1605: a report whose writer died. No cut makes a test pass or be lost silently.
#[test]
fn a_cut_off_junit_report_is_incomplete() {
    let whole = concat!(
        "<?xml version=\"1.0\"?>\n<testsuites><testsuite name=\"s\">",
        "<testcase name=\"first\"/>",
        "<testcase name=\"second\"><failure message=\"boom\">at a.cpp:3</failure></testcase>",
        "</testsuite></testsuites>"
    );
    let read = |xml: &str, artifact: bool| {
        let files = match artifact {
            true => vec![("artifacts/check/report.xml".to_owned(), xml.as_bytes())],
            false => vec![],
        };
        parse(ParserKind::Junit, xml.as_bytes(), None, &Reports { files })
    };
    let second = whole.find("<testcase name=\"second").unwrap();
    for artifact in [true, false] {
        let p = read(whole, artifact);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert_eq!(p.tests.len(), 2);
        for (cut, _) in whole.char_indices().skip(second) {
            let p = read(&whole[..cut], artifact);
            assert_eq!(p.tests[0].name, "first");
            assert_eq!(p.tests[0].outcome, Outcome::Pass);
            let closed = cut >= whole.find("</testsuite>").unwrap();
            assert_eq!(p.tests.len(), 1 + usize::from(closed), "{cut}");
            assert_eq!(p.errors.len(), 1, "{cut}");
            assert!(p.errors[0].message.contains("incomplete"), "{cut}");
            assert_eq!(p.errors[0].source.is_some(), artifact);
        }
        let cut = whole.find("</failure>").unwrap();
        let p = read(&whole[..cut], artifact);
        let told = &p.errors[0];
        assert!(told.message.contains("the test second, which failed: boom"));
        assert_eq!((told.start, told.end), (second as u64, cut as u64));
    }
    // A cut before the first element, and other text of a log after a whole report.
    assert!(
        read("<?xml version=\"1.0\"?>\n", true).errors[0]
            .message
            .contains("incomplete")
    );
    let p = read(&format!("{whole}\nwarning: a < b\n"), false);
    assert!(p.errors.is_empty(), "{:?}", p.errors);
    // A log that ends in the first start tag, and an element that another's end closes.
    for xml in [
        "running\n<testsuite name=\"s\"",
        "<testsuite><testcase name=\"a\"></testsuite>",
    ] {
        let p = read(xml, false);
        assert_eq!(p.errors.len(), 1, "{xml}");
        assert!(p.errors[0].message.contains("incomplete"), "{xml}");
        assert!(p.tests.is_empty(), "{xml}");
    }
}

#[test]
fn hgl_test() {
    let (p, _) = run(ParserKind::HglTest, "hgl-test.txt");
    let t: Vec<_> = p
        .tests
        .iter()
        .map(|t| (t.name.as_str(), t.outcome))
        .collect();
    assert_eq!(
        t,
        [
            ("rejection demo.calc::rejects_cycles", Outcome::Pass),
            ("rejection demo.calc::rejects_bad_key", Outcome::Fail),
            ("executable demo.calc::adds", Outcome::Pass),
            ("executable demo.calc::divides", Outcome::Fail),
            ("executable demo.calc::streams", Outcome::Skip),
        ]
    );
    assert_eq!(
        p.tests[1].message,
        "expected rejection type/type.mismatch at cases/pack.hgl:13:9\ngot none"
    );
    let e: Vec<_> = p
        .errors
        .iter()
        .map(|e| (e.file.as_deref(), e.line, e.code.as_deref()))
        .collect();
    assert_eq!(
        e,
        [
            (Some("cases/pack.hgl"), Some(12), Some("type/type.mismatch")),
            (Some("cases/units.hgl"), Some(4), None),
        ]
    );
    // Totals alone.
    let q = parse(
        ParserKind::HglTest,
        b"rejection cases: 3 passed, 0 failed\nexecutable cases: 5 passed, 1 failed, 2 not run\n",
        None,
        &Reports { files: vec![] },
    );
    assert_eq!(q.unnamed, (8, 1, 2));
}

/// hgl-ai#3071
#[test]
fn hgl_progress_is_no_error() {
    let none = Reports { files: vec![] };
    let progress = "hgl: reading: 6 files, 6 modules (0.09s)
hgl: checking (0.23s)
hgl: checking... (10.00s)
hgl: preparing the runtime library... (10.61s)
hgl: compiling... 4 of 9 units, 2 running (1m05s)
hgl: compiling: 9 of 9 units (3m05s)
hgl: running...
hgl: testing: 1 of 1 case (3.20s)
hgl: done: 3 files, 2 modules, 0 diagnostics; reading 0.10s, checking 3m05s; 12.34s in all
passed   executable  demo.calc::adds
";
    let p = parse(ParserKind::HglTest, progress.as_bytes(), None, &none);
    assert_eq!(p.errors, []);
    assert_eq!(p.tests.len(), 1);
    // The summary keeps the first 20 errors: progress must not take their place.
    let failures = [
        "no test is named `missing` (TST-14)",
        "cannot read core/lib.hgl: permission denied",
        "reading core/lib.hgl failed",
        "running demo.app failed: 2",
        "done with errors",
    ];
    let mut log = progress.repeat(3);
    for failure in failures {
        log.push_str(&format!("hgl: {failure}\n"));
    }
    let p = parse(ParserKind::HglTest, log.as_bytes(), None, &none);
    let messages: Vec<_> = p.errors.iter().map(|e| e.message.as_str()).collect();
    assert_eq!(messages, failures);
}

#[test]
fn lines_with_patterns_and_defaults() {
    let log = fixture("lines.txt");
    let pats = Patterns {
        error: vec![r"^ERROR (?P<file>[^:]+):(?P<line>\d+): (?P<message>.*)$".into()],
        warning: vec![r"^WARN\s+(?P<file>[^:]+):(?P<line>\d+): (?P<message>.*)$".into()],
    };
    let p = parse(
        ParserKind::Lines,
        &log,
        Some(&pats),
        &Reports { files: vec![] },
    );
    assert_eq!(p.errors.len(), 1);
    assert_eq!(p.errors[0].count, 2);
    assert_eq!(p.errors[0].message, "unknown native `hgl.add2`");
    assert_eq!(
        (p.errors[0].file.as_deref(), p.errors[0].line),
        (Some("core/lib.hgl"), Some(7))
    );
    assert_eq!(p.warnings[0].message, "deprecated spelling");
    let d = parse(
        ParserKind::Lines,
        b"ok\nerror: disk full\nWarning: slow\nfatal error: gone\n",
        None,
        &Reports { files: vec![] },
    );
    let m: Vec<_> = d.errors.iter().map(|e| e.message.as_str()).collect();
    assert_eq!(m, ["disk full", "gone"]);
    assert_eq!(d.warnings[0].message, "slow");
}

/// The recipes kept in the repository parse and validate.
#[test]
fn repository_recipes_validate() {
    let dir = Path::new(".").join("tests/fixtures/recipes");
    let mut n = 0;
    for e in std::fs::read_dir(&dir).unwrap() {
        let p = e.unwrap().path();
        if p.extension().is_some_and(|x| x == "toml") {
            let text = std::fs::read_to_string(&p).unwrap();
            let r = hgl_ai_builder::Recipe::parse(&text)
                .unwrap_or_else(|e| panic!("{}: {e}", p.display()));
            assert_eq!(p.file_stem().unwrap().to_str().unwrap(), r.repo);
            n += 1;
        }
    }
    assert_eq!(n, 6);
}
