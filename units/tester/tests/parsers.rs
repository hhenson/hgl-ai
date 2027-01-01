//! Every parser against a small real-looking sample (`tests/fixtures/`).

use std::path::Path;

use hgl_ai_tester::parse::{Outcome, Parsed, Reports, parse};
use hgl_ai_tester::recipe::{ParserKind, Patterns};
use hgl_ai_tester::summary::Collect;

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

/// hgl-ai#8089: libtest's `--report-time` puts the time behind the result.
#[test]
fn cargo_tests_with_and_without_a_time() {
    let log = b"test a::plain ... ok\n\
        test a::timed ... ok <1.234s>\n\
        test b::plain ... FAILED\n\
        test b::timed ... FAILED <0.005s>\n\
        test c::named <1s> ... ok\n\
        test c::both <1s> ... FAILED <12.000s>\n\
        test c::skipped ... ignored\n\
        \n\
        failures:\n\
        \n\
        ---- b::timed stdout ----\n\
        thread 'b::timed' panicked at src/lib.rs:3:5:\n\
        too slow\n";
    let p = parse(ParserKind::Cargo, log, None, &Reports { files: vec![] });
    let t: Vec<_> = p
        .tests
        .iter()
        .map(|t| (t.name.as_str(), t.outcome))
        .collect();
    assert_eq!(
        t,
        [
            ("a::plain", Outcome::Pass),
            ("a::timed", Outcome::Pass),
            ("b::plain", Outcome::Fail),
            ("b::timed", Outcome::Fail),
            ("c::named <1s>", Outcome::Pass),
            ("c::both <1s>", Outcome::Fail),
            ("c::skipped", Outcome::Skip),
        ]
    );
    assert_eq!(p.tests[3].message, "too slow\nat src/lib.rs:3:5");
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
    let (p, log) = run(ParserKind::Msvc, "msvc.txt");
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
            (Some(r"C:\out\a.obj"), None, None, Some("LNK2019")),
            (
                Some(r"C:\Program Files (x86)\sdk\a.h"),
                Some(7),
                Some(3),
                Some("C2065")
            ),
        ]
    );
    assert_eq!(p.errors[0].message, "'widht': undeclared identifier");
    assert!(
        p.errors[1].message.ends_with("referenced in function main"),
        "the project suffix is cut"
    );
    let kinds: Vec<_> = p.warnings.iter().map(|w| w.kind()).collect();
    assert_eq!(kinds, ["C4101", "C4996", "D9002", "C4996", "C4996"]);
    let evidence = |f: &hgl_ai_tester::parse::Found| at(&log, f.start, f.end);
    assert_eq!(
        evidence(&p.errors[3]),
        r"C:\out\a.obj : error LNK2019: unresolved external symbol f"
    );
    assert_eq!(
        evidence(&p.errors[4]),
        r"C:\Program Files (x86)\sdk\a.h(7,3): error C2065: undeclared identifier"
    );
    for (warning, message) in p.warnings[3..].iter().zip(["use [old]", "use [new]"]) {
        assert_eq!(warning.message, message);
        assert_eq!(warning.count, 2);
        assert_eq!(
            evidence(warning),
            format!("a.cpp(3): warning C4996: {message}")
        );
    }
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
    use hgl_ai_tester::build::{BUILD_VERSION, Summary};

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
fn incomplete_xml_keeps_completed_failures_across_reports_and_logs() {
    for kind in [ParserKind::Junit, ParserKind::Catch2] {
        for tail in [
            "<testcase name='cut'><failure>",
            "<testcase name='cut",
            "</testsuite",
            "</wrong>",
            "</testsuite><!--",
            "<![CDATA[",
            "",
        ] {
            let xml = format!("<testsuite><testcase name='bad'><failure/></testcase>{tail}");
            let reports = Reports {
                files: vec![
                    ("broken.xml".into(), xml.as_bytes()),
                    ("complete.xml".into(), b"<testsuite/>"),
                ],
            };
            for p in [
                parse(kind, b"", None, &reports),
                parse(kind, xml.as_bytes(), None, &Reports { files: vec![] }),
            ] {
                assert!(p.incomplete_xml, "{tail:?}");
                assert_eq!(p.tests.len(), 1);
                assert_eq!(p.tests[0].outcome, Outcome::Fail);
            }
        }
    }
}

#[test]
fn unnamed_xml_observations_keep_diagnostics_without_retry_keys() {
    let bad = "<testcase classname='c'><failure message='bad'/></testcase>";
    let xml = format!(
        "<testsuite>{bad}<testcase classname='c' name=''/><testcase name=' \t'/></testsuite>"
    );
    for kind in [ParserKind::Junit, ParserKind::Catch2] {
        let reports = Reports {
            files: vec![("a.xml".into(), xml.as_bytes())],
        };
        let p = parse(kind, xml.as_bytes(), None, &reports);
        assert_eq!(p.tests.len(), 6);
        assert!(p.tests.iter().all(|t| t.xml_id.is_none()));
        for (failed, source) in [(&p.tests[0], None), (&p.tests[3], Some("a.xml"))] {
            assert_eq!(failed.outcome, Outcome::Fail);
            assert_eq!(failed.source.as_deref(), source);
            assert_eq!(failed.message, "bad");
            assert_eq!(at(xml.as_bytes(), failed.start, failed.end), bad);
        }
    }
}

#[test]
fn xml_identity_normalizes_literal_whitespace_before_references() {
    for kind in [ParserKind::Junit, ParserKind::Catch2] {
        for template in [
            "<testsuites name='a_b'><testsuite><testcase name='x'/></testsuite></testsuites>",
            "<testsuite name='a_b'><testcase name='x'/></testsuite>",
            "<testsuite><testcase classname='a_b' name='x'/></testsuite>",
            "<testsuite><testcase name='a_b'/></testsuite>",
        ] {
            let key = |sep: &str| {
                let xml = template.replace('_', sep);
                let p = parse(kind, xml.as_bytes(), None, &Reports { files: vec![] });
                p.tests[0].xml_id.unwrap()
            };
            let space = key(" ");
            for sep in ["\t", "\n", "\r", "\r\n", "&#x20;"] {
                assert_eq!(key(sep), space, "{kind:?} {template} {sep:?}");
            }
            for sep in ["&#9;", "&#xA;", "&#13;", "  ", "\n\r"] {
                assert_ne!(key(sep), space, "{kind:?} {template} {sep:?}");
            }
        }
    }
}

#[test]
fn anonymous_xml_wrappers_leave_the_named_hierarchy_intact() {
    for kind in [ParserKind::Junit, ParserKind::Catch2] {
        let suite = "<testsuite name='s'><testcase classname='c' name='x'/></testsuite>";
        let key = |xml: &str| {
            let p = parse(kind, xml.as_bytes(), None, &Reports { files: vec![] });
            assert!(!p.incomplete_xml);
            p.tests[0].xml_id.unwrap()
        };
        let plain = key(suite);
        for attr in ["", " name=''", " name=' \t'", " tests='1'"] {
            let wrapped = format!("<testsuites{attr}>{suite}</testsuites>");
            assert_eq!(key(&wrapped), plain);
            let named = |inner: &str| format!("<testsuites name='g'>{inner}</testsuites>");
            assert_eq!(key(&named(&wrapped)), key(&named(suite)));
            assert_ne!(key(&named(&wrapped)), plain);
        }
    }
}

#[test]
fn quoted_and_malformed_comment_openers_do_not_hide_inline_failures() {
    let broken = "<testcase name='broken'><failure/></testcase>";
    let saved = Reports {
        files: vec![(
            "passing.xml".into(),
            b"<testsuite><testcase name='ok'/></testsuite>",
        )],
    };
    for kind in [ParserKind::Junit, ParserKind::Catch2] {
        for (prefix, tail, incomplete) in [
            ("expected \"<!--\"", "<!-- trailer -->", false),
            ("expected '<!--'", "-->", false),
            ("expected \"<!-- comment\"", "expected \"-->\"", false),
            ("expected \"<!-- <!-- comment\"", "expected \"-->\"", false),
            ("expected 'a <!-- <!-- <!-- b'", "expected '-->'", false),
            (
                "expected 'prefix <!-- comment'",
                "expected 'end -->'",
                false,
            ),
            ("expected `<!-- comment`", "expected `-->`", false),
            ("log: <!-- fragment", "another fragment -->", true),
            ("<!--", "<!-- trailer -->", true),
            ("<!-- text -- text", "-->", true),
            ("<!--", "", true),
        ] {
            let log = format!("<testsuite/>\n{prefix}\n<testsuite>{broken}</testsuite>\n{tail}");
            let p = parse(kind, log.as_bytes(), None, &saved);
            assert_eq!(p.incomplete_xml, incomplete, "{log}");
            assert_eq!(p.tests.len(), 2);
            let failure = &p.tests[0];
            assert_eq!(failure.outcome, Outcome::Fail);
            assert_eq!(at(log.as_bytes(), failure.start, failure.end), broken);
        }
        let invalid = b"<testsuite><!-- outer <!-- inner --> </testsuite>";
        for p in [
            parse(kind, invalid, None, &saved),
            parse(
                kind,
                b"",
                None,
                &Reports {
                    files: vec![("invalid.xml".into(), invalid)],
                },
            ),
        ] {
            assert!(p.incomplete_xml);
        }
        let line =
            format!("expected \"<!-- start\" <testsuite>{broken}</testsuite> expected \"-->\"");
        let preamble = format!(
            "<?xml version='1.0'?>\nexpected \"<!-- comment\"\n<testsuite>{broken}</testsuite>\nexpected \"-->\"\n<testsuite/>"
        );
        for log in [line, preamble] {
            let p = parse(kind, log.as_bytes(), None, &saved);
            assert_eq!(p.tests[0].outcome, Outcome::Fail, "{log}");
            assert_eq!(at(log.as_bytes(), p.tests[0].start, p.tests[0].end), broken);
        }
    }
}

#[test]
fn quoted_markup_is_log_text_through_the_closing_quote() {
    let fake = "<testsuite><testcase name='example'/></testsuite>";
    let real = "<testcase name='real'><failure/></testcase>";
    for kind in [ParserKind::Junit, ParserKind::Catch2] {
        for diagnostic in [
            format!(r#"expected "<!-- {fake} -->""#),
            format!(r#"expected "<!-- <!-- {fake} -->" and "{fake}""#),
            format!(r#"expected "escaped \" <!-- {fake} -->""#),
            format!("expected '<!-- {} -->'", fake.replace('\'', "\"")),
        ] {
            for gap in [" ", "\n", "\r\n"] {
                let log = format!("{diagnostic}{gap}<testsuite>{real}</testsuite>");
                let p = parse(kind, log.as_bytes(), None, &Reports { files: vec![] });
                assert!(!p.incomplete_xml, "{log}");
                assert_eq!(p.tests.len(), 1, "{log}");
                let t = &p.tests[0];
                assert_eq!(t.outcome, Outcome::Fail);
                assert_eq!(at(log.as_bytes(), t.start, t.end), real);
            }
        }
    }
}

#[test]
fn processing_instructions_cannot_supply_xml_cases() {
    let fake = "<testsuite><testcase name='example'/></testsuite>";
    let real = "<testcase name='real'/>";
    for kind in [ParserKind::Junit, ParserKind::Catch2] {
        let read = |log: &str| parse(kind, log.as_bytes(), None, &Reports { files: vec![] });
        for decl in ["", "<?xml version='1.0'?>\n"] {
            for target in ["example", "xml-stylesheet", "a.b:hint"] {
                let instruction = format!("<?{target} a > b\n{fake} <!-- {fake} --> ?>");
                let xml = format!(
                    "{decl}{instruction}<?other {fake}?><testsuite>{instruction}{real}</testsuite>{instruction}"
                );
                for p in [
                    read(&xml),
                    parse(
                        kind,
                        b"",
                        None,
                        &Reports {
                            files: vec![("report.xml".into(), xml.as_bytes())],
                        },
                    ),
                ] {
                    assert!(!p.incomplete_xml, "{xml}");
                    assert_eq!(p.tests.len(), 1, "{xml}");
                    let t = &p.tests[0];
                    assert_eq!(at(xml.as_bytes(), t.start, t.end), real);
                }
                let cut = read(&format!("{decl}<?{target} {fake}"));
                assert!(cut.incomplete_xml);
                assert!(cut.tests.is_empty());
            }
        }
        let cdata = read(&format!("<![CDATA[{fake}]]><testsuite/>"));
        assert!(cdata.tests.is_empty());
        for malformed in [
            format!("<?xml version='1.0' {fake} <?end?> <testsuite/>"),
            format!("diagnostic: \"<!-- <!--\n{fake}"),
            format!("<![CDATA[{fake}"),
        ] {
            assert!(read(&malformed).incomplete_xml, "{malformed}");
        }
    }
}

#[test]
fn xml_spans_do_not_clear_same_line_diagnostic_text() {
    let case = "<testcase name='real'><failure/></testcase>";
    let passing = "<testsuite><testcase name='x'/></testsuite>";
    for kind in [ParserKind::Junit, ParserKind::Catch2] {
        for prefix in [
            "<detail/>",
            "<detail><child/></detail>",
            "<detail/> <other/>",
            "<testsuite/>",
            "<testsuites><testsuite/></testsuites>",
        ] {
            for (start, end) in [("<?hint", "?>"), ("<!--", "-->"), ("<![CDATA[", "]]>")] {
                let span = format!("{start}\n<testsuite>{case}</testsuite>\n{end}\n{passing}");
                let log = format!("diagnostic: {prefix} {span}");
                let p = parse(kind, log.as_bytes(), None, &Reports { files: vec![] });
                assert!(p.incomplete_xml, "{log}");
                assert_eq!(p.tests.len(), 1, "{log}");
                let t = &p.tests[0];
                assert_eq!(t.outcome, Outcome::Fail);
                assert_eq!(at(log.as_bytes(), t.start, t.end), case);

                for lead in [
                    format!("{prefix} "),
                    format!("diagnostic: {prefix}\r\n"),
                    "diagnostic: <detail>\n</detail> ".into(),
                    "diagnostic: <testsuite>\r</testsuite> ".into(),
                ] {
                    let control = format!("{lead}{span}");
                    let p = parse(kind, control.as_bytes(), None, &Reports { files: vec![] });
                    assert!(!p.incomplete_xml, "{control}");
                    assert_eq!(p.tests.len(), 1, "{control}");
                    assert_eq!(p.tests[0].name, "x");
                }
            }
        }
    }
}

#[test]
fn broken_closing_tag_cannot_take_the_next_suite_opener() {
    for prefix in [
        "diagnostic: </detail\n",
        "</detail",
        "</a </b\r\n",
        "diagnostic: </detail \"\n",
        "</detail\">",
        "</detail'>",
        "</detail\"",
        "</detail '",
    ] {
        check_recovered_suite(prefix);
    }
}

#[test]
fn malformed_diagnostic_openers_cannot_supply_cases_inside_a_suite() {
    let example = "<testcase name='example'><failure/></testcase>";
    let real = "<testcase name='real'><failure/></testcase>";
    for kind in [ParserKind::Junit, ParserKind::Catch2] {
        for diagnostic in [
            r#"<detail example="<sample>\"/>"#.to_string(),
            r#"<detail example='<sample>\'/>"#.to_string(),
            "<system-out><detail </system-out>".to_string(),
            format!("<system-out><detail {example}</system-out>"),
            format!("<system-err><a><b {example}</system-err>"),
            format!("<diagnostic <inner {example}</diagnostic>"),
            format!("<system-out {example}</system-out>"),
            format!("<system-err type='trace'\n{example}</system-err>"),
            format!("<detail<testsuite>{example}</testsuite></detail>"),
            format!("<detail <detail <inner/></detail>{example}</detail>"),
            format!("<detail></wrong>{example}</detail>"),
        ] {
            for (before, after) in [("", ""), (real, ""), ("", real)] {
                let report = format!("<testsuite>{before}{diagnostic}{after}</testsuite>");
                let saved = Reports {
                    files: vec![("saved.xml".into(), report.as_bytes())],
                };
                for (p, source) in [
                    (
                        parse(kind, report.as_bytes(), None, &Reports { files: vec![] }),
                        None,
                    ),
                    (parse(kind, b"", None, &saved), Some("saved.xml")),
                ] {
                    assert!(p.incomplete_xml, "{report}");
                    assert_eq!(
                        p.tests.len(),
                        usize::from(!before.is_empty() || !after.is_empty()),
                        "{report}"
                    );
                    if let Some(t) = p.tests.first() {
                        assert_eq!(t.outcome, Outcome::Fail);
                        assert_eq!(t.source.as_deref(), source);
                        assert_eq!(at(report.as_bytes(), t.start, t.end), real);
                    }
                }
            }
        }
    }
}

#[test]
fn malformed_multiline_attributes_end_before_the_next_failure() {
    for newline in ["\n", "\r", "\r\n"] {
        for tag in [
            format!(r#"<detail example="prefix{newline}<sample>\"/>"#),
            format!(r#"<detail example='<sample>{newline}suffix\'/>"#),
            format!(r#"<detail example="<sample>{newline}other" kind='test'/>"#),
        ] {
            check_recovered_suite(&tag);
            check_diagnostic_in_report(&tag);
        }
    }
}

#[test]
fn quoted_examples_may_close_elements_opened_before_the_escape() {
    let case = "<testcase name='example'><failure/></testcase>";
    for tag in [
        format!(r#"<detail example="<sample>\"/>{case}</sample>"></detail>"#),
        format!(r#"<detail example="<sample>\"/>{case}">"quoted body"</detail>"#),
        format!(r#"<detail example="x < y <sample>\"/>{case}"></detail>"#),
        format!(r#"<detail example="<sample>\"/>x < y {case}">x < y</detail>"#),
        format!(r#"<detail example="x < y <sample>\"/>{case}</sample>">"quoted body"</detail>"#),
        format!(r#"<detail example="x < y <sample>\"/>{case}" kind="demo">"body"</detail>"#),
        format!(r#"<detail example="x < y <sample>\"/>{case}</sample>"/>"#),
        format!(
            r#"<detail example='x < y <sample>\'/>{}'> 'quoted body' </detail>"#,
            case.replace('\'', "\"")
        ),
        format!(r#"<detail example="<sample>\"/>{case}</sample> trailing text"></detail>"#),
        format!(r#"<detail example="<sample>\"/>{case}</sample>">body</detail>"#),
        format!(r#"<detail example="<sample>\"/>{case} trailing text"/>"#),
        format!(r#"<detail example="<sample>\"/>{case}<!-- example -->"></detail>"#),
        format!(r#"<detail example="<outer><sample>\"/>{case}</sample></outer>"/>"#),
        format!(r#"<detail example="<sample><sample>\"/>{case}</sample>"></detail>"#),
        format!(
            r#"<detail example='<sample>\'/>{}</sample>'></detail>"#,
            case.replace('\'', "\"")
        ),
    ] {
        let report = format!("<testsuite>{tag}</testsuite>");
        let saved = Reports {
            files: vec![("saved.xml".into(), report.as_bytes())],
        };
        for kind in [ParserKind::Junit, ParserKind::Catch2] {
            for p in [
                parse(kind, report.as_bytes(), None, &Reports { files: vec![] }),
                parse(kind, b"", None, &saved),
            ] {
                assert!(p.incomplete_xml, "{report}");
                assert!(p.tests.is_empty(), "{report}");
            }
        }
        check_diagnostic_in_report(&tag);
    }
}

#[test]
fn quotes_in_character_data_do_not_reopen_a_self_closing_tag() {
    for tag in [
        r#"<detail example="<sample></sample> code="/>expected ">""#,
        r#"<detail example="<a><b/></a><sample attr="/>expected "/>""#,
        r#"<detail example='<sample></sample> code='/>expected '>'"#,
        r#"<detail example="<!-- </detail> --> code="/>expected ">""#,
        r#"<detail example="<![CDATA[</detail>]]> code="/>expected ">""#,
        r#"<detail example="<sample>\"/>expected ">""#,
        r#"<detail example="<sample></sample>\"/>expected "/>""#,
    ] {
        check_recovered_suite(tag);
        check_diagnostic_in_report(tag);
    }
}

#[test]
fn malformed_attribute_ending_in_equals_keeps_the_tag_boundary() {
    for tag in [
        r#"<detail example="<sample attr="/>"#,
        r#"<detail example="</sample><sample attr="/>"#,
        r#"<detail example='</sample><sample attr='/>"#,
        r#"<detail example="</sample><sample attr="/>expected ">""#,
        r#"<detail example="</sample><testcase name="/>expected ">""#,
        r#"<detail example="</detail><testcase classname='x > y'> name="/>expected ">""#,
        r#"<detail example="</detail><testcase classname='x > y'/> name="/>expected ">""#,
        r#"<detail example="<!-- </detail> --><testcase name="/>expected ">""#,
        r#"<detail example="<![CDATA[</detail>]]><testcase name="/>expected ">""#,
        r#"<detail example="<?hint </detail>?><testcase name="/>expected ">""#,
        r#"<detail example="<detail></detail><testcase name="/>expected ">""#,
        r#"<detail example="x < y </sample><sample attr="/>"#,
        r#"<detail example='<sample attr='/>"#,
        r#"<detail example="<sample attr=" kind='trace'/>"#,
        r#"<detail example="<sample attr=" kind="trace"/>"#,
        r#"<detail example="<sample attr=" kind="> threshold"/>"#,
        r#"<detail example="<sample attr="/>">""#,
    ] {
        check_recovered_suite(tag);
        check_diagnostic_in_report(tag);
    }
}

#[test]
fn unterminated_attribute_cannot_borrow_a_sibling_quote() {
    for tag in [
        r#"<detail attr="unterminated</detail>"#,
        r#"<detail><part attr="unterminated</detail>"#,
        r#"<detail><part attr="unterminated</part></detail>"#,
        r#"<detail><row><part attr="unterminated</part></row></detail>"#,
        r#"<detail><row><part attr="unterminated</row></detail>"#,
        r#"<detail><detail><detail attr="unterminated</detail></detail></detail>"#,
        "<detail><part attr='unterminated</detail>",
    ] {
        check_recovered_suite(tag);
        check_diagnostic_in_report(tag);
    }
}

#[test]
fn inner_diagnostic_closes_survive_a_later_paired_report_attribute() {
    let real = r#"<testcase name="real"><failure/></testcase>"#;
    let threshold = r#"<testcase name="> threshold"><failure/></testcase>"#;
    for tag in [
        r#"<detail><detail attr="unterminated</detail><testcase name="> example"/></detail>"#,
        r#"<detail><detail attr="unterminated</detail><testcase name="> example"><failure/></testcase></detail>"#,
        r#"<detail><row><row><part attr="unterminated</row><testcase name="> example"/></row></detail>"#,
        r#"<detail><detail attr="unterminated</detail></other></detail>"#,
        r#"<detail><detail attr="unterminated</detail><other></detail>"#,
        r#"<detail><detail attr="unterminated</other></detail></detail>"#,
        r#"<detail><detail attr="unterminated<other></detail></detail>"#,
    ] {
        check_report_failure(tag, real, "");
        check_report_failure(tag, threshold, "");
    }
}

#[test]
fn quoted_greater_than_in_a_sibling_attribute_does_not_end_the_opener() {
    for (tag, case) in [
        (
            r#"<detail attr="unterminated</detail>"#,
            r#"<testcase classname='x > y' name="> threshold"><failure/></testcase>"#,
        ),
        (
            r#"<detail><part attr="unterminated</part></detail>"#,
            r#"<testcase file='a/>b' classname='x > y' name="> threshold"><failure/></testcase>"#,
        ),
        (
            "<detail><part attr='unterminated</part></detail>",
            r#"<testcase classname="x > y" name='> threshold'><failure/></testcase>"#,
        ),
    ] {
        check_report_failure(tag, case, "");
    }
}

#[test]
fn escaped_attribute_cannot_end_inside_later_xml() {
    for suffix in [
        r#"expected ">""#,
        r#"expected "/>""#,
        r#"expected " > ""#,
        r#"">"quoted body"</other>"#,
        r#"<![CDATA[">]]>"#,
        r#"<![CDATA[example > "/>]]>"#,
        r#"<!-- "> -->"#,
        r#"<?hint "/>?>"#,
        r#"<system-out>"></system-out>"#,
        r#"<system-err>line > "/></system-err>"#,
    ] {
        check_report_failure(
            r#"<detail example="<sample>\"/>"#,
            "<testcase name='real'><failure/></testcase>",
            suffix,
        );
    }
    check_report_failure(
        r#"<detail example="<sample>\"/>"#,
        r#"<testcase name='real'><failure>"></failure></testcase>"#,
        "",
    );
    // The depth is the same as at the escape, but the open element changed.
    check_report_failure(
        r#"<detail example="<sample>\"/>"#,
        "<testcase name='real'><failure/></testcase>",
        r#"</sample><sample>"></sample>"#,
    );
}

#[test]
fn escaped_diagnostic_attributes_keep_examples_opaque() {
    let case = "<testcase name='example'><failure/></testcase>";
    let suite = format!("<testsuite>{case}</testsuite>");
    for tag in [
        format!(r#"<detail example="<sample>\"/>{suite}"></detail>"#),
        format!(r#"<detail example="<sample>\"/>{suite}" kind='trace'/>"#),
        format!(r#"<detail example="<sample>\"/>{suite}" kind="trace"></detail>"#),
        format!(r#"<detail example="<sample>\"/>{suite}\"/>{suite}"/>"#),
        format!(
            r#"<detail example='<sample>\'/>{}'></detail>"#,
            suite.replace('\'', "\"")
        ),
    ] {
        let log = format!("diagnostic: {tag}");
        for kind in [ParserKind::Junit, ParserKind::Catch2] {
            let p = parse(kind, log.as_bytes(), None, &Reports { files: vec![] });
            assert!(p.incomplete_xml, "{log}");
            assert!(p.tests.is_empty(), "{log}");
        }
        check_recovered_suite(&log);
        check_diagnostic_in_report(&tag.replace("<testsuite>", "").replace("</testsuite>", ""));
    }
}

fn check_diagnostic_in_report(tag: &str) {
    for real in [
        "<testcase name='real'><failure/></testcase>",
        r#"<testcase name="real"><failure/></testcase>"#,
        r#"<testcase name = "> threshold"><failure/></testcase>"#,
        "<testcase name='> threshold'><failure/></testcase>",
    ] {
        check_report_failure(tag, real, "");
    }
}

fn check_report_failure(tag: &str, real: &str, suffix: &str) {
    let report = format!("<testsuite>{tag}{real}{suffix}</testsuite>");
    let saved = Reports {
        files: vec![("saved.xml".into(), report.as_bytes())],
    };
    for kind in [ParserKind::Junit, ParserKind::Catch2] {
        for (p, source) in [
            (
                parse(kind, report.as_bytes(), None, &Reports { files: vec![] }),
                None,
            ),
            (parse(kind, b"", None, &saved), Some("saved.xml")),
        ] {
            assert!(p.incomplete_xml, "{report}");
            assert_eq!(p.tests.len(), 1, "{report}");
            let t = &p.tests[0];
            assert_eq!(t.outcome, Outcome::Fail);
            assert_eq!(t.source.as_deref(), source);
            assert_eq!(at(report.as_bytes(), t.start, t.end), real);
        }
    }
}

#[test]
fn result_bodies_keep_nested_text_and_recover_at_their_own_close() {
    let real = "<testcase name='real'><failure/></testcase>";
    for kind in [ParserKind::Junit, ParserKind::Catch2] {
        for (body, incomplete, message) in [
            ("<detail><part </detail>", true, ""),
            ("<detail><failure </detail>", true, ""),
            ("<detail><error </detail>", true, ""),
            ("<detail><child><failure><error </detail>", true, ""),
            ("<detail><failure </unrelated></detail>", true, ""),
            (r#"<detail><part attr="unterminated</detail>"#, true, ""),
            ("<detail><part attr='unterminated</detail>", true, ""),
            (
                "<detail><failure>nested</failure></detail>",
                false,
                "nested",
            ),
            ("<part ", true, ""),
            ("<detail><part>value</detail>", true, "value"),
            (
                "before<detail>nested<![CDATA[ & text]]></detail>after",
                false,
                "beforenested & textafter",
            ),
        ] {
            for result in ["failure", "error"] {
                let first =
                    format!("<testcase name='first'><{result}>{body}</{result}></testcase>");
                let report = format!("<testsuite>\n  {first}\n  {real}\n</testsuite>");
                let saved = Reports {
                    files: vec![("saved.xml".into(), report.as_bytes())],
                };
                for (p, source) in [
                    (
                        parse(kind, report.as_bytes(), None, &Reports { files: vec![] }),
                        None,
                    ),
                    (parse(kind, b"", None, &saved), Some("saved.xml")),
                ] {
                    assert_eq!(p.incomplete_xml, incomplete, "{report}");
                    assert_eq!(p.tests.len(), 2, "{report}");
                    assert_eq!(p.tests[0].message, message, "{report}");
                    for (test, original) in p.tests.iter().zip([first.as_str(), real]) {
                        assert_eq!(test.outcome, Outcome::Fail);
                        assert_eq!(test.source.as_deref(), source);
                        assert_eq!(at(report.as_bytes(), test.start, test.end), original);
                    }
                }
            }
        }
    }
}

#[test]
fn broken_outer_diagnostics_do_not_expose_example_suites() {
    let example = "<testsuite><testcase name='example'><failure/></testcase></testsuite>";
    let first = "<testsuite><testcase name='first'/></testsuite>";
    for wrapper in [
        format!("<diagnostic {example}</diagnostic>"),
        format!("<diagnostic\n<detail {example}</diagnostic>"),
        format!("<diagnostic <diagnostic>{example}</diagnostic>{example}</diagnostic>"),
        format!("<diagnostic attr='>' {example}<!-- </diagnostic> -->{example}</diagnostic>"),
    ] {
        for prefix in ["", first] {
            let log = format!("{prefix}{wrapper}");
            for kind in [ParserKind::Junit, ParserKind::Catch2] {
                let saved = Reports {
                    files: vec![("saved.xml".into(), log.as_bytes())],
                };
                for p in [
                    parse(kind, log.as_bytes(), None, &Reports { files: vec![] }),
                    parse(kind, b"", None, &saved),
                ] {
                    assert!(p.incomplete_xml, "{log}");
                    assert_eq!(p.tests.len(), usize::from(!prefix.is_empty()), "{log}");
                    assert!(p.tests.iter().all(|t| t.name == "first"));
                }
            }
        }
        check_recovered_suite(&wrapper);
    }
}

#[test]
fn malformed_quoted_attributes_do_not_promote_examples() {
    let fake = "<testsuite><testcase name='fake'><failure/></testcase></testsuite>";
    for tag in [
        r#"<detail example="<sample>\"/>"#,
        r#"<detail example='<sample>\'/>"#,
    ] {
        check_recovered_suite(&format!("{tag}\n"));
    }
    check_recovered_suite(&format!("diagnostic: <detail example=\"{fake}\"/> "));
    check_recovered_suite(&format!("<detail example=\"{fake}\" kind='test'/> "));
    check_recovered_suite(&format!("<detail example=\"{fake}\">{fake}</detail>"));
    check_recovered_suite(&format!(
        "<diagnostic><detail example=\"{fake}\"/></diagnostic>"
    ));
}

#[test]
fn explicit_outer_close_ends_malformed_diagnostic() {
    for prefix in [
        "<diagnostic><detail></diagnostic>",
        "<diagnostic><detail><child/></other></diagnostic>",
        "<diagnostic><detail</diagnostic>",
        "<diagnostic></detail</diagnostic>",
        "<d><d><broken></d><testsuite><testcase name='fake'><failure/></testcase></testsuite></d>",
        "<d></other><!-- </d> --><testsuite><testcase name='fake'><failure/></testcase></testsuite></d>",
    ] {
        check_recovered_suite(prefix);
    }
}

fn check_recovered_suite(prefix: &str) {
    let case = "<testcase name='real'><failure/></testcase>";
    let log = format!("{prefix}<testsuite>{case}</testsuite>");
    for kind in [ParserKind::Junit, ParserKind::Catch2] {
        let p = parse(kind, log.as_bytes(), None, &Reports { files: vec![] });
        assert!(p.incomplete_xml, "{log}");
        assert_eq!(p.tests.len(), 1, "{log}");
        let t = &p.tests[0];
        assert_eq!(t.outcome, Outcome::Fail);
        assert_eq!(at(log.as_bytes(), t.start, t.end), case);
    }
}

#[test]
fn inline_suites_must_be_document_roots() {
    let suite = "<testsuite><testcase name='x'/></testsuite>";
    let broken = "<testcase name='real'><failure/></testcase>";
    for kind in [ParserKind::Junit, ParserKind::Catch2] {
        let read = |log: &str| parse(kind, log.as_bytes(), None, &Reports { files: vec![] });
        for nested in [
            format!("<diagnostic>{suite}</diagnostic>"),
            format!(
                "<d:message attr='>'>\n<example><testsuites>{suite}</testsuites></example>\n</d:message>"
            ),
            format!("<outer><inner/>\n<!-- </outer> --><?hint </outer>?>{suite}</outer>"),
            format!("<outer><![CDATA[</outer>]]>{suite}</outer>"),
        ] {
            let p = read(&nested);
            assert!(p.incomplete_xml && p.tests.is_empty(), "{nested}");
            let log = format!("{nested}<testsuite>{broken}</testsuite>");
            let recovered = read(&log);
            assert!(recovered.incomplete_xml);
            assert_eq!(recovered.tests.len(), 1);
            let t = &recovered.tests[0];
            assert_eq!(t.outcome, Outcome::Fail);
            assert_eq!(at(log.as_bytes(), t.start, t.end), broken);
        }
        let p = read(&format!("<message key='>'><detail/></message>{suite}"));
        assert!(!p.incomplete_xml);
        assert_eq!(p.tests.len(), 1);
        for wrapper in [
            format!("<diagnostic>{suite}"),
            format!("<diagnostic>{suite}</other>"),
            format!("<diagnostic><testsuite>{broken}</testsuite></diagnostic>"),
            format!(
                "<testsuite><system-out><testsuite>{broken}</testsuite></system-out></testsuite>"
            ),
        ] {
            let p = read(&wrapper);
            assert!(p.incomplete_xml && p.tests.is_empty(), "{wrapper}");
        }
    }
}

#[test]
fn prior_errors_do_not_change_standalone_metadata_boundaries() {
    let fake = "<testsuite><testcase name='example'><failure/></testcase></testsuite>";
    let ok = "<testsuite><testcase name='ok'/></testsuite>";
    for kind in [ParserKind::Junit, ParserKind::Catch2] {
        for (start, end) in [("<!--", "-->"), ("<?hint", "?>"), ("<![CDATA[", "]]>")] {
            for prefix in [
                "diagnostic: expected \"",
                "log: <?fragment",
                "log: <!--",
                "log: <![CDATA[",
            ] {
                let log = format!("{prefix}\n{start}\n{fake}\n{end}\n{ok}");
                let p = parse(kind, log.as_bytes(), None, &Reports { files: vec![] });
                assert!(p.incomplete_xml, "{log}");
                assert!(p.tests.is_empty(), "{log} {:?}", p.tests);
            }
        }
    }
}

#[test]
fn terminated_diagnostic_metadata_keeps_following_failure_on_same_line() {
    let broken = "<testcase name='broken'><failure/></testcase>";
    for kind in [ParserKind::Junit, ParserKind::Catch2] {
        for span in [
            "<?example <literal>?>",
            "<![CDATA[<literal>]]>",
            "<? <literal>?>",
        ] {
            let log = format!("diagnostic: {span} <testsuite>{broken}</testsuite>");
            let p = parse(kind, log.as_bytes(), None, &Reports { files: vec![] });
            assert!(p.incomplete_xml, "{log}");
            assert_eq!(p.tests.len(), 1, "{log}");
            let t = &p.tests[0];
            assert_eq!(t.outcome, Outcome::Fail);
            assert_eq!(at(log.as_bytes(), t.start, t.end), broken);
        }
    }
}

#[test]
fn ambiguous_log_metadata_cannot_hide_a_failure() {
    let ok = "<testsuite><testcase name='ok'/></testsuite>";
    let failure = "<testcase name='broken'><failure/></testcase>";
    for kind in [ParserKind::Junit, ParserKind::Catch2] {
        for (opener, end) in [("<?example", "?>"), ("<![CDATA[", "]]>")] {
            let line = format!("expected {opener} <testsuite>{failure}</testsuite> expected {end}");
            assert!(parse(kind, line.as_bytes(), None, &Reports { files: vec![] }).incomplete_xml);
        }
        for (opener, end) in [("<?example", "?>"), ("<!--", "-->"), ("<![CDATA[", "]]>")] {
            for newline in ["\n", "\r\n", "\r"] {
                let log = format!(
                    "{ok}{newline}diagnostic: expected {opener}{newline}<testsuite>{failure}</testsuite>{newline}diagnostic: expected \"{end}\""
                );
                let p = parse(kind, log.as_bytes(), None, &Reports { files: vec![] });
                assert!(p.incomplete_xml, "{log}");
                assert_eq!(p.tests.len(), 2, "{log}");
                let broken = &p.tests[1];
                assert_eq!(broken.outcome, Outcome::Fail);
                assert_eq!(at(log.as_bytes(), broken.start, broken.end), failure);

                let standalone =
                    format!("{opener}{newline}<testsuite>{failure}</testsuite>{newline}{end}{ok}");
                let p = parse(
                    kind,
                    standalone.as_bytes(),
                    None,
                    &Reports { files: vec![] },
                );
                assert!(!p.incomplete_xml, "{standalone}");
                assert_eq!(p.tests.len(), 1);
                assert_eq!(p.tests[0].name, "ok");
            }
        }
    }
}

#[test]
fn broken_quotes_before_markup_disqualify_retry_evidence() {
    for kind in [ParserKind::Junit, ParserKind::Catch2] {
        for quote in ['"', '\'', '`'] {
            for newline in ["\n", "\r\n", "\r"] {
                let log = format!(
                    "diagnostic: expected {quote}{newline}<testsuite><testcase name='broken'/></testsuite>{newline}{quote}{newline}<testsuite/>"
                );
                let p = parse(kind, log.as_bytes(), None, &Reports { files: vec![] });
                assert!(p.incomplete_xml, "{log}");
                assert!(p.tests.is_empty(), "{log}");
            }
        }
    }
}

#[test]
fn saved_xml_needs_one_suite_root_and_cases_under_suites() {
    let case = "<testcase name='example'/>";
    for kind in [ParserKind::Junit, ParserKind::Catch2] {
        let read = |xml: &str| {
            parse(
                kind,
                b"",
                None,
                &Reports {
                    files: vec![("saved.xml".into(), xml.as_bytes())],
                },
            )
        };
        let valid = format!("\u{feff}<?xml version='1.0'?><testsuite>{case}</testsuite>");
        let p = read(&valid);
        assert!(!p.incomplete_xml);
        assert_eq!(p.tests.len(), 1);
        assert_eq!(at(valid.as_bytes(), p.tests[0].start, p.tests[0].end), case);
        for xml in [
            format!("{case}<testsuite/>"),
            format!("<testsuite/><testsuite>{case}</testsuite>"),
            format!("<testsuite><system-out>{case}</system-out></testsuite>"),
            format!("<testsuite attr='{case}'/>"),
        ] {
            let p = read(&xml);
            assert!(p.incomplete_xml, "{xml}");
            assert!(p.tests.is_empty(), "{xml}");
        }
    }
}

#[test]
fn unsupported_declarations_never_supply_test_cases() {
    let fake = "<testsuite><testcase name='broken'/></testsuite>";
    for kind in [ParserKind::Junit, ParserKind::Catch2] {
        for xml in [
            format!("<!DOCTYPE testsuite [\n  <!ENTITY sample \">{fake}\">\n]>\n<testsuite/>"),
            "<?xml version='1.0'?><!DOCTYPE testsuite SYSTEM 'example'><testsuite/>".into(),
            format!("<!ENTITY sample \">{fake}\"><testsuite/>"),
            format!("<testsuite><!other \">{fake}\"></testsuite>"),
        ] {
            for p in [
                parse(kind, xml.as_bytes(), None, &Reports { files: vec![] }),
                parse(
                    kind,
                    b"",
                    None,
                    &Reports {
                        files: vec![("saved.xml".into(), xml.as_bytes())],
                    },
                ),
            ] {
                assert!(p.incomplete_xml, "{xml}");
                assert!(p.tests.is_empty(), "{xml}");
            }
        }
    }
}

#[test]
fn comments_before_and_between_inline_reports_cannot_add_cases() {
    let comment = "<!-- Example: <testsuite> -->";
    let fake = "<!-- <?xml version='1.0'?><testsuite><testcase name='fake'><failure/></testcase></testsuite> -->";
    let case = "<testcase name='real'/>";
    let report = format!("<testsuite>{case}</testsuite>");
    let log = format!(
        "{comment}\n{report} wasn't \"bad\" {fake}\n  <!--\n{report}\n-->\n{comment}{report}"
    );
    for kind in [ParserKind::Junit, ParserKind::Catch2] {
        let saved = Reports {
            files: vec![("saved.xml".into(), report.as_bytes())],
        };
        let p = parse(kind, log.as_bytes(), None, &saved);
        assert!(!p.incomplete_xml);
        assert_eq!(p.tests.len(), 3);
        assert!(p.tests.iter().all(|t| t.outcome == Outcome::Pass));
        for test in &p.tests[..2] {
            assert_eq!(at(log.as_bytes(), test.start, test.end), case);
        }
        assert_eq!(p.tests[2].source.as_deref(), Some("saved.xml"));
        let cut = format!("<!-- {report}");
        assert!(parse(kind, cut.as_bytes(), None, &saved).incomplete_xml);
    }
}

#[test]
fn inline_xml_skips_noise_between_reports_and_checks_each_root() {
    let prefix = "hello < 2\n<testsuites><testsuite><testcase name='one'/></testsuite></testsuites>\nelapsed < 1s\n";
    for kind in [ParserKind::Junit, ParserKind::Catch2] {
        let read = |log: &str| parse(kind, log.as_bytes(), None, &Reports { files: vec![] });
        let first = read(prefix);
        assert!(!first.incomplete_xml);
        assert_eq!(first.tests.len(), 1);
        for cut in [
            "<?xml version='1.0'?>",
            "<testsuite",
            "<testsuite><testcase name='two'><failure>",
        ] {
            let p = read(&format!("{prefix}{cut}"));
            assert!(p.incomplete_xml, "{cut}");
            assert_eq!(p.tests.len(), 1);
        }
        let case = "<testcase name='two'><failure/></testcase>";
        let log = format!("{prefix}<?xml version='1.0'?>\n<testsuite>{case}</testsuite> cost < 5");
        let p = read(&log);
        assert!(!p.incomplete_xml);
        assert_eq!(p.tests.len(), 2);
        let failed = &p.tests[1];
        assert_eq!(failed.outcome, Outcome::Fail);
        assert_eq!(at(log.as_bytes(), failed.start, failed.end), case);
    }
}

#[test]
fn same_named_cases_in_different_xml_suites_keep_both_byte_ranges() {
    let fail = "<testcase name='x'><failure message='first'/></testcase>";
    let pass = "<testcase name='x'/>";
    for kind in [ParserKind::Junit, ParserKind::Catch2] {
        for xml in [
            format!("<testsuite>{fail}</testsuite>\nelapsed < 1s\n<testsuite>{pass}</testsuite>"),
            format!(
                "<testsuites><testsuite name='a'>{fail}</testsuite><testsuite name='b'>{pass}</testsuite></testsuites>"
            ),
        ] {
            let p = parse(kind, xml.as_bytes(), None, &Reports { files: vec![] });
            assert!(!p.incomplete_xml);
            assert_eq!(p.tests.len(), 2);
            for (test, (expected, snippet)) in p
                .tests
                .iter()
                .zip([(Outcome::Fail, fail), (Outcome::Pass, pass)])
            {
                assert_eq!(test.name, "x");
                assert_eq!(test.outcome, expected);
                assert!(test.source.is_none());
                assert_eq!(at(xml.as_bytes(), test.start, test.end), snippet);
            }
        }
    }
}

/// pytest prints the arguments of a failed test. The report itself is another file.
#[test]
fn printed_objects_in_a_log_are_not_a_broken_report() {
    let failure = |object: &str| {
        format!(
            "=================== FAILURES ===================\n\
             ____ test_wiring[dmap-session] ____\n\n\
             run = {object}, in_session = True\n\n\
             >       assert places == expected\n\
             E       ValueError: not enough values to unpack (expected 2, got 0)\n\n\
             FAILED tests/test_wiring.py::test_wiring[dmap-session]\n"
        )
    };
    let read = |log: &str| {
        parse(
            ParserKind::Junit,
            log.as_bytes(),
            None,
            &Reports { files: vec![] },
        )
    };
    let passed = r#"<testsuite><testcase name="ok"/></testsuite>"#;
    let cut = r#"<testsuite><testcase name="ok"/><testcase name="cut">"#;
    for object in [
        "<function _distribute_a_graph at 0x000001A36CCEE840>",
        "<function test.<locals>.<lambda> at 0x7f00>",
        "<tests.Graph object at 0x7f00>",
        "<bound method Graph.distribute of <tests.Graph object at 0x7f00>>",
        "<built-in function len>",
        "<module 'sys' (built-in)>",
        "<Perm.R|W: 3>",
        "<Color.NONE: None>",
        r#"<Token.QUOTE: "'">"#,
        "<class 'int'>",
        "<class 'test.<locals>.Graph'>",
        "<module 'graphs' from 'tests/graphs.py'>",
        "<Color.RED: 1>",
        "<Color.RED: 'red'>",
    ] {
        let log = failure(object);
        let p = read(&log);
        assert!(!p.incomplete_xml && p.tests.is_empty(), "{log}");
        let p = read(&format!("{log}{passed}\n"));
        assert!(!p.incomplete_xml && p.tests.len() == 1, "{log}");
        // What follows it on the line or below is still read.
        for broken in [cut, "<testcase name=\"cut\">", "<wrapper>", "</testsuite>"] {
            for log in [format!("{log}{broken}\n"), format!("{object} {broken}\n")] {
                assert!(read(&log).incomplete_xml, "{log}");
            }
        }
    }
    // A tag, a part of a report or a line that ends too early is still not text.
    for object in [
        "<wrapper>",
        "<wrapper open>",
        "<wrapper size=\"1\">",
        "<wrapper size=1 at 0x7f00>",
        "<testcase at 0x7f00>",
        "<failure 'int'>",
        "</wrapper at 0x7f00>",
        "<function f at 0x7f00",
        "<function <testcase> at 0x7f00>",
        "<bound method Graph.run of <testcase object at 0x7f00>>",
        "<bound method Graph.run of <tests.Graph object at 0x7f00>",
        "<bound method Graph.run of <tests.Graph object at 0xzz>>",
        "<bound method Graph.run of <class 'testcase'>>",
        "<bound method Graph.run of <class 'tests.Graph'>",
        "<bound method Graph.run of <class 'tests.Graph' `>>",
        "<bound method Graph.run of <tests.Graph.<locals> object at 0x7f00>>",
        "<built-in function len extra>",
        "<module 'sys' (built-in) extra>",
        "<Perm.R||W: 3>",
        "<Color.NONE: NoneMore>",
        r#"<Token.QUOTE: "unfinished'>"#,
        r#"<Token.QUOTE: "'\">"#,
        "<Token.TICK: '`' `>",
    ] {
        let log = failure(object);
        assert!(read(&log).incomplete_xml, "{log}");
    }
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
        assert!(!p.incomplete_xml && !q.incomplete_xml, "{file}");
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
            let r = hgl_ai_tester::Recipe::parse(&text)
                .unwrap_or_else(|e| panic!("{}: {e}", p.display()));
            assert_eq!(p.file_stem().unwrap().to_str().unwrap(), r.repo);
            n += 1;
        }
    }
    assert_eq!(n, 6);
}
