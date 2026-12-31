use super::*;

fn told_by(log: &str, limits: &Failed) -> String {
    let choice = choose(log.as_bytes(), 0..log.len() as u64, limits);
    let shown = |ranges: &[Range<u64>]| {
        let masked = crate::log::redacted_ranges(log.as_bytes(), ranges).unwrap();
        render(&masked, limits.failed_line_bytes as usize)
    };
    let (reasons, last) = (shown(&choice.reasons), shown(&choice.last));
    choice.message(String::new(), reasons, last, "LOG")
}

fn told(log: &str) -> String {
    told_by(log, &Failed::default())
}

/// The lines before the last ones and the closing line.
fn reasons(log: &str) -> Vec<String> {
    let told = told(log);
    let reasons = told.lines().take_while(|l| !l.starts_with('['));
    reasons.map(str::to_owned).collect()
}

fn warnings(count: usize) -> String {
    let one = "warning[lint/unused]: `x` is unused\n  ┌─ cases/w.hgl:3:9\n  │\n3 │     let x = \"error: no\";\n  │         ^\n\n";
    one.repeat(count)
}

#[test]
fn each_tool_has_its_reason_blocks() {
    for (tool, log, want) in [
        (
            "cargo test",
            "setup\n\nthread 'a::b' (12) panicked at src/lib.rs:3:5:\nassertion `left == right` failed: sums\n  left: 1\n right: 2\nnote: run with `RUST_BACKTRACE=1`\n\nfailures:\n",
            &[
                "thread 'a::b' (12) panicked at src/lib.rs:3:5:",
                "assertion `left == right` failed: sums",
                "  left: 1",
                " right: 2",
                "note: run with `RUST_BACKTRACE=1`",
            ][..],
        ),
        (
            "cargo test, a message longer than a block",
            "thread 'a' panicked at src/lib.rs:3:5:\n1\n2\n3\n4\n5\n6\n7\n8\n9\n  left: 1\n right: 2\n",
            &[
                "thread 'a' panicked at src/lib.rs:3:5:",
                "1",
                "2",
                "3",
                "4",
                "5",
                "6",
                "7",
                "  left: 1",
                " right: 2",
            ],
        ),
        (
            "hgl test",
            "passed   executable  demo::a\nFAILED   executable  demo::b\n    error: at cases/b.hgl:3:1: 1 == 2\n    got 1\nnot run  executable  demo::c\n    no target\nFAILED   rejection   demo::d\n    got none\nrejection cases: 0 passed, 1 failed\n",
            &[
                "FAILED   executable  demo::b",
                "    error: at cases/b.hgl:3:1: 1 == 2",
                "    got 1",
                "FAILED   rejection   demo::d",
                "    got none",
            ],
        ),
        (
            "hgl and rustc",
            "error[type/mismatch]: no key\n  ┌─ cases/p.hgl:12:9\n12 │ let k = \"x: error: y\";\n\ncases/u.hgl:4:1: unit imports itself\nwarning: unused\n --> src/a.rs:1:1\n\nerror: expected `;`\n --> src/lib.rs:1:2\n\nerror: could not compile `demo` (lib) due to 1 previous error\n",
            &[
                "error[type/mismatch]: no key",
                "  ┌─ cases/p.hgl:12:9",
                "12 │ let k = \"x: error: y\";",
                "cases/u.hgl:4:1: unit imports itself",
                "error: expected `;`",
                " --> src/lib.rs:1:2",
            ],
        ),
        (
            "C++, CMake and ninja",
            "[1/4] Building CXX object a.o\nFAILED: a.o\ng++ -c a.cpp\na.cpp:3:5: error: 'x' was not declared\n    3 | x;\na.cpp:9:9: warning: unused\n    9 | int y;\na.cpp:(.text+0x1d): undefined reference to `f()'\nb.cpp(12): error C2065: 'z': undeclared\nCMake Error at CMakeLists.txt:12 (find_package):\n  not found\n\nninja: build stopped\n",
            &[
                "FAILED: a.o",
                "g++ -c a.cpp",
                "a.cpp:3:5: error: 'x' was not declared",
                "    3 | x;",
                "a.cpp:(.text+0x1d): undefined reference to `f()'",
                "b.cpp(12): error C2065: 'z': undeclared",
                "CMake Error at CMakeLists.txt:12 (find_package):",
                "  not found",
            ],
        ),
        (
            "Catch2 and doctest",
            "a.cpp:5: FAILED:\n  CHECK( a == b )\nwith expansion:\n  1 == 2\n\nb.cpp:7: ERROR: CHECK( a == b ) is NOT correct!\n  values: CHECK( 1 == 2 )\n\n=====\n",
            &[
                "a.cpp:5: FAILED:",
                "  CHECK( a == b )",
                "with expansion:",
                "  1 == 2",
                "b.cpp:7: ERROR: CHECK( a == b ) is NOT correct!",
                "  values: CHECK( 1 == 2 )",
            ],
        ),
        (
            "Python",
            "Traceback (most recent call last):\n  File \"a.py\", line 1, in f\nKeyError: 'a'\n\nDuring handling of the above exception, another exception occurred:\n\nTraceback (most recent call last):\n  File \"a.py\", line 3, in g\ndemo.LoadError: no a\n\n>   assert 1 == 2\nE   assert 1 == 2\nE     at index 0\n\na.py:3: AssertionError\n",
            &[
                "demo.LoadError: no a",
                "E   assert 1 == 2",
                "E     at index 0",
            ],
        ),
    ] {
        assert_eq!(reasons(log), want, "{tool}");
    }
}

/// The shape of #4603: a panic with the output of `hgl test`, whose warnings come last.
#[test]
fn a_case_among_passed_ones_and_warnings_is_named_with_its_difference() {
    let passed = |from: usize| -> String {
        let rows = from..from + 60;
        rows.map(|n| format!("passed   executable  demo::c{n}\n"))
            .collect()
    };
    let log = format!(
        "---- suite stdout ----\nthread 'suite' panicked at tests/suite.rs:9:5:\n{}FAILED   executable  demo::replay\n    the traces differ\n    expected [1], got [2]\n{}{}hgl: testing... (1.20s)\n",
        passed(0),
        passed(60),
        warnings(14)
    );
    assert_eq!(
        told(&log),
        "thread 'suite' panicked at tests/suite.rs:9:5:\nFAILED   executable  demo::replay\n    \
         the traces differ\n    expected [1], got [2]\n[the last lines]\n---- suite stdout ----\n\
         [reasons 2, shown 2; left out: passed lines 120, warnings 14; whole log: LOG]"
    );
    // The parser's first line of that panic is a case that passed.
    let choice = choose(log.as_bytes(), 0..log.len() as u64, &Failed::default());
    let first = "passed   executable  demo::c0".to_owned();
    assert!(
        !choice
            .message(first, vec![], vec![], "LOG")
            .contains("::c0")
    );
}

#[test]
fn an_error_before_a_thousand_lines_of_warnings_is_shown() {
    let log = format!(
        "error[name/unknown]: no `y`\n  ┌─ cases/a.hgl:1:1\n\n{}",
        warnings(200)
    );
    let told = told(&log);
    assert!(told.starts_with("error[name/unknown]: no `y`\n  ┌─ cases/a.hgl:1:1\n[reasons 1,"));
    assert_eq!(told.lines().count(), 3);

    // Without a reason the last lines are shown, and no warning among them.
    let shown = self::told(&format!("one\ntwo\n{}killed\n", warnings(200)));
    assert_eq!(shown, "[warnings are left out: 200]\none\ntwo\nkilled");
    // A log of warnings alone has nothing else to show.
    assert!(self::told(&warnings(1)).contains("`x` is unused"));
}

#[test]
fn every_block_gives_two_lines_before_one_gives_more() {
    let cases = |count: usize| -> String {
        let rows = (0..count)
            .map(|n| format!("FAILED   executable  demo::c{n}\n    why {n}\n    a\n    b\n"));
        rows.collect()
    };
    let shown = reasons(&cases(12));
    assert_eq!(shown.len(), 30);
    for n in 0..12 {
        assert!(shown.contains(&format!("FAILED   executable  demo::c{n}")));
        assert!(shown.contains(&format!("    why {n}")));
    }
    assert!(told(&cases(20)).contains("[reasons 20, shown 15;"));

    // The settings bound the reasons and the last lines together.
    let log = format!("{}end\n", cases(12));
    for (failed_lines, blocks, last) in [(1, 1, 0), (4, 2, 1), (40, 12, 10)] {
        let limits = Failed {
            failed_lines,
            ..Default::default()
        };
        let choice = choose(log.as_bytes(), 0..log.len() as u64, &limits);
        assert_eq!(choice.blocks_shown, blocks);
        let told = told_by(&log, &limits);
        let end = told.lines().skip_while(|l| *l != "[the last lines]");
        assert_eq!(end.count().saturating_sub(2), last, "{told}");
    }
}

#[test]
fn long_values_are_shown_around_their_first_difference() {
    let value = |odd: &str| format!("\"{}{odd}{}\"", "é".repeat(700), "z".repeat(700));
    let log = format!(
        "thread 'a' panicked at a.rs:1:1:\nassertion `left == right` failed\n  left: {}\n right: {}\n",
        value("LEFT"),
        value("RIGHT")
    );
    let shown = reasons(&log);
    assert!(
        shown[2].starts_with("  left: [differs at 702] …é"),
        "{}",
        shown[2]
    );
    assert!(shown[2].contains("éLEFTz") && shown[3].contains("éRIGHTz"));
    for width in [40, 41, 300] {
        let limits = Failed {
            failed_line_bytes: width,
            ..Default::default()
        };
        let told = told_by(&log, &limits);
        let values: Vec<_> = told.lines().skip(2).take(2).collect();
        assert!(
            values.iter().all(|l| l.len() <= width as usize),
            "{values:?}"
        );
        assert!(values[0].contains("[differs at 702]") && values[1].contains("[differs at 702]"));
    }
    // One value that goes on where the other ends, and two that are the same.
    let (short, long) = ("a".repeat(400), "a".repeat(700));
    let (l, r) = difference(&format!("left: {short}"), &format!("right: {long}"), 300).unwrap();
    assert!(l.contains("[differs at 401]") && l.ends_with('a') && r.ends_with('…'));
    assert!(difference(&format!("left: {long}"), &format!("right: {long}"), 300).is_none());
}

#[test]
fn a_secret_that_a_reason_holds_is_masked() {
    let key = "PRIVATE KEY-----";
    let log = format!(
        "-----BEGIN {key}\nerror: secret1\nsecret2\n-----END {key}\n\nerror: password=hunter2 refused\n"
    );
    let told = told(&log);
    assert!(told.contains("error: [redacted]"), "{told}");
    assert!(!told.contains("secret1") && !told.contains("secret2") && !told.contains("hunter2"));
}

#[test]
fn the_reasons_of_several_tests_share_one_tests_lines() {
    let one = "thread 'a' panicked at a.rs:1:1:\nwhy\nmore\n\n";
    let log = one.repeat(20);
    let parts = (0..20).map(|n| (n * one.len()) as u64..((n + 1) * one.len()) as u64);
    let ranges = pooled(log.as_bytes(), parts, &Failed::default());
    let lines: usize = ranges
        .iter()
        .map(|r| log[r.start as usize..r.end as usize].lines().count())
        .sum();
    assert_eq!((ranges.len(), lines), (15, 30));
}
