use super::*;

fn told_by(log: &str, limits: &Failed) -> String {
    told_of(log, String::new(), false, limits)
}

fn told_of(log: &str, first: String, report: bool, limits: &Failed) -> String {
    let choice = choose(log.as_bytes(), 0..log.len() as u64, report, limits);
    let wanted: Vec<_> = choice.wanted().cloned().collect();
    let shown = show(
        log.as_bytes(),
        &wanted,
        None,
        limits.failed_line_bytes as usize,
    )
    .unwrap();
    choice.message(first, &mut shown.into_iter(), "LOG")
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
            "a.cpp:5: FAILED:\n  CHECK( a == b )\nwith expansion:\n  1 == 2\n\nb.cpp:7: ERROR: CHECK( a == b ) is NOT correct!\n  values: CHECK( 1 == 2 )\n\nERROR: CHECK( c ) is NOT correct!\n  values: CHECK( 0 )\n\n=====\n",
            &[
                "a.cpp:5: FAILED:",
                "  CHECK( a == b )",
                "with expansion:",
                "  1 == 2",
                "b.cpp:7: ERROR: CHECK( a == b ) is NOT correct!",
                "  values: CHECK( 1 == 2 )",
                "ERROR: CHECK( c ) is NOT correct!",
                "  values: CHECK( 0 )",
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
         [reasons 2, shown 2; parser 0; block lines 1,3; left out: passed lines 120, warnings 14; output: LOG]"
    );
    // The parser's first line of that panic is a case that passed.
    let choice = choose(
        log.as_bytes(),
        0..log.len() as u64,
        false,
        &Failed::default(),
    );
    let first = "passed   executable  demo::c0".to_owned();
    assert!(
        !choice
            .message(first, &mut std::iter::empty(), "LOG")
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
    assert_eq!(
        shown,
        "one\ntwo\nkilled\n[no reason found; lines before these 0; parser 0; left out: warnings 200; output: LOG]"
    );
    assert!(self::told(&warnings(1)).starts_with("[no reason found; lines before these 6; "));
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
        let choice = choose(log.as_bytes(), 0..log.len() as u64, false, &limits);
        assert_eq!(choice.reasons.len(), blocks);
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
    let limits = Failed::default();
    let mut pool = Pool::new(&limits);
    for file in 0..20 {
        let part = 0..one.len() as u64;
        pool.read(file, one.as_bytes(), part, false).unwrap();
    }
    let wanted = pool.wanted(20).concat();
    let lines: usize = wanted
        .iter()
        .map(|w| match w {
            Wanted::Lines { range, .. } => {
                let text = &one[range.start as usize..range.end as usize];
                text.lines().count()
            }
            Wanted::Pair(_) => 2,
        })
        .sum();
    assert_eq!((wanted.len(), lines), (15, 30));
}

/// What a scan holds is bounded by what can be shown, whatever the log's length.
#[test]
fn a_long_log_is_read_in_one_pass_with_few_lines_held() {
    let limits = Failed::default();
    let long = "x".repeat(3 * READ as usize);
    let log = format!("{}\n{long}\nend", "error: e\n\nplain\n".repeat(20_000));
    let part = Part::read(log.as_bytes(), 0..log.len() as u64, false, &limits).unwrap();
    assert_eq!((part.found, part.blocks.len()), (20_000, 30));
    assert!(part.plain.lines.len() <= 40 && part.any.lines.len() <= 40);
    let held: Vec<_> = part.plain.lines.iter().rev().take(2).collect();
    let text = |l: &Line| &log[l.range.start as usize..l.range.end as usize];
    assert_eq!(text(held[0]), "end");
    assert_eq!(text(held[1]).trim_end(), long);
}

#[test]
fn a_reason_without_a_blank_line_before_it_has_its_own_block() {
    let blocks = |log: &str| {
        let all = 0..log.len() as u64;
        choose(log.as_bytes(), all, false, &Failed::default()).blocks
    };
    for (log, want) in [
        (
            "error: a\nassertion failed: b\nKeyError: 'c'\n  left: 1\n right: 2\n",
            4,
        ),
        (
            "assertion failed: a\nassertion `left == right` failed\n  left: 1\n right: 2\n",
            2,
        ),
        ("  left: 1\n right: 2\n  left: 3\n right: 4\n", 2),
        // The details of one panic, and what comes after them.
        (
            "thread 'a' panicked at a.rs:1:1:\nassertion `left == right` failed: m\nmore\n  left: 1\n right: 2\n",
            1,
        ),
        (
            "thread 'a' panicked at a.rs:1:1:\nassertion failed: a\nassertion failed: b\n",
            2,
        ),
        (
            "thread 'a' panicked at a.rs:1:1:\nthe script failed\nKeyError: 'a'\n",
            2,
        ),
    ] {
        assert_eq!(blocks(log), want, "{log}");
    }
}

#[test]
fn only_what_a_warning_prints_goes_with_it() {
    let log = "error: a\n\nwarning: unused\n    the document has no title\n";
    assert!(told(log).contains("[the last lines]\n    the document has no title\n"));
    let log = "a.cpp:1:2: warning: unused\n    1 | int y;\n      |     ^\n      |     ~~\na.cpp:1:1: note: here\n    the end\n";
    assert!(told(log).starts_with("    the end\n[no reason found; lines before these 5; "));
}

/// `error: could not compile` says nothing of why.
#[test]
fn an_echo_is_in_no_block_and_not_among_the_last_lines() {
    let log = "error[E1]: a\nerror: could not compile `x` (lib) due to 1 previous error\nend\n";
    let told = told(log);
    assert!(
        told.starts_with("error[E1]: a\n[the last lines]\nend\n[reasons 1,"),
        "{told}"
    );
}

#[test]
fn values_that_differ_after_a_whole_log_reply_are_compared() {
    let same = "s".repeat(70 << 10);
    let log = format!("assertion `left == right` failed\n  left: {same}A\n right: {same}B\n");
    let shown = reasons(&log);
    let at = format!("[differs at {}] …", same.len() + 1);
    assert!(
        shown[1].contains(&at) && shown[1].ends_with("sA"),
        "{}",
        shown[1]
    );
    assert!(
        shown[2].contains(&at) && shown[2].ends_with("sB"),
        "{}",
        shown[2]
    );
}

/// The reasons that a report's failure shows, and how many there are.
fn reported(log: &str) -> (Vec<String>, usize) {
    let limits = Failed::default();
    let told = told_of(log, String::new(), true, &limits);
    let reasons = told.lines().take_while(|l| !l.starts_with('['));
    let blocks = choose(log.as_bytes(), 0..log.len() as u64, true, &limits).blocks;
    (reasons.map(str::to_owned).collect(), blocks)
}

#[test]
fn a_report_shows_its_texts_without_their_tags() {
    let long = "n".repeat(400);
    for (log, want, blocks) in [
        (
            format!("<testcase name=\"{long}\"><failure message=\"m\" type=\"{long}\">the body</failure><system-out>x</system-out></testcase>"),
            &["m", "the body"][..],
            1,
        ),
        (
            format!("<testcase name=\"{long}\"><error type='{long}' message='a &lt; b&#10;c'/></testcase>"),
            &["a < b c"],
            1,
        ),
        (
            "<testcase name=\"a\">\n<failure message=\"m &gt; n\">thread 'a' panicked at a.rs:1:1:\nassertion `left == right` failed\n  left: &quot;1&quot;\n right: 2</failure></testcase>\n<testcase/>".into(),
            &["thread 'a' panicked at a.rs:1:1:", "assertion `left == right` failed", "  left: \"1\"", " right: 2"],
            1,
        ),
        (
            "<failure><![CDATA[error: no <a></a>]]></failure>".into(),
            &["error: no <a></a>"],
            1,
        ),
        // The text begins in the next line, or the start tag goes on there.
        ("<failure type=\"x\">\n\nit is so\n  1 == 2\n</failure>\nother".into(), &["it is so", "  1 == 2"], 1),
        ("<failure message=\"it is\nso\" type=\"x\"/>".into(), &["it is", "so"], 1),
        ("<failure/>".into(), &["<failure/>"], 1),
        // Attributes over several lines, and one that reads as if it held another.
        ("<failure\n  type=\"x\"\n\n  message = \"the actual reason\"/>".into(), &["the actual reason"], 1),
        ("<testcase\n  name=\"error: no\">\n<failure type='a message=\"no\" > b' message='yes'\n>\nthe body\n</failure\n></testcase>".into(), &["yes", "the body"], 1),
        ("<failure message=\"\nit is\">\nerror: so</failure>".into(), &["it is", "error: so"], 2),
        ("<failure data-message=\"no\">it is so</failure>".into(), &["it is so"], 1),
        ("<Expression success=\"false\"\n  filename=\"a.cpp\" line=\"3\">\n<Original>\n a == b\n</Original>".into(), &["<Expression success=\"false\"", "  filename=\"a.cpp\" line=\"3\">", " a == b"], 1),
        ("<Expression success=\"true\" filename=\"a.cpp\">\n</Expression>\n<error/>".into(), &["<error/>"], 1),
        // A section has its tags and entities as they are, also over several lines.
        ("<failure><![CDATA[error: expected </testcase> before end]]></failure>".into(), &["error: expected </testcase> before end"], 1),
        ("<failure><![CDATA[error: no </failure> &lt;\n<failure message=\"x\"> -->\n]]></failure><system-out>x</system-out>".into(), &["error: no </failure> &lt;", "<failure message=\"x\"> -->"], 1),
        ("<failure>error: a &lt; b<!-- error: c\nerror: d --></failure>".into(), &["error: a < b"], 1),
        // What a broken tag leaves open ends at the next one.
        ("<failure message=\"m\"\n<error>error: e</error>".into(), &["m", "error: e"], 2),
    ] {
        assert_eq!(reported(&log), (want.iter().map(|l| l.to_string()).collect(), blocks), "{log}");
    }
}

/// What ends in the part that is not kept leaves nothing open.
#[test]
fn a_report_goes_on_after_a_line_that_is_too_long() {
    let limits = Failed::default();
    let long = |c: &str| c.repeat(READ_REPORT as usize);
    for (cut, held) in [
        (format!("<failure><![CDATA[{}]]></failure>", long("x")), 1),
        (format!("<failure type=\"{}\"/>", long("x")), 0),
        (format!("<failure>{}error: e</failure>", long(" ")), 0),
        (format!("{}<failure>", long(" ")), 0),
    ] {
        let log = format!("{cut}\nplain\n<failure>it is so</failure>\n");
        let part = Part::read(log.as_bytes(), 0..log.len() as u64, true, &limits).unwrap();
        assert_eq!(part.found, held + 1);
        let last = part.blocks.last().unwrap();
        let text = |l: &Line| log[l.range.start as usize..l.range.end as usize].to_owned();
        assert_eq!(last.iter().map(text).collect::<Vec<_>>(), ["it is so"]);
    }
}

#[test]
fn the_sides_of_a_reports_comparison_have_no_tags() {
    let same = "s".repeat(70 << 10);
    let log = format!(
        "<failure message=\"m\">assertion failed\n  left: {same}A\n right: {same}AB</failure></testcase>"
    );
    let (shown, _) = reported(&log);
    let at = format!("[differs at {}] …", same.len() + 2);
    assert!(
        shown[1].contains(&at) && shown[1].ends_with("sA"),
        "{}",
        shown[1]
    );
    assert!(
        shown[2].contains(&at) && shown[2].ends_with("sAB"),
        "{}",
        shown[2]
    );
}

#[test]
fn a_secret_in_a_report_is_masked_before_its_text_is_read() {
    let log = "<failure message=\"it is password=&quot;hunter2 wide&quot; refused\">x</failure>";
    let told = told_of(log, String::new(), true, &Failed::default());
    assert!(
        told.starts_with("it is [redacted] refused\nx\n[reasons 1,"),
        "{told}"
    );
}

/// All others are shortened when they are masked.
#[test]
fn only_a_long_comparison_is_kept_whole() {
    let long = "x".repeat(200 << 10);
    let log =
        format!("error: {long}\n{long}\n\n  left: {long}1\n right: {long}2\n\n{long}\n{long}\n");
    let choice = choose(
        log.as_bytes(),
        0..log.len() as u64,
        false,
        &Failed::default(),
    );
    let kinds = |wanted: &[Wanted]| -> Vec<bool> {
        let pair = |w| matches!(w, &Wanted::Pair(_));
        wanted.iter().map(pair).collect()
    };
    assert_eq!(kinds(&choice.reasons.concat()), [false, false, true]);
    assert_eq!(kinds(&choice.last), [false, false]);
}

/// Two long sides that are the same, as of `assert_ne!`, are cut and not compared.
#[test]
fn a_line_that_is_cut_frees_its_rest() {
    let line = short("x".repeat(1 << 20), 300);
    assert!(line.len() <= 300 && line.capacity() < 1000);
}

/// Several tests can have the same output, or outputs that overlap.
#[test]
fn what_is_shown_twice_is_the_same_for_each() {
    let same = "s".repeat(1000);
    let log = format!("  left: {same}1\n right: {same}2\nend\n");
    let choice = choose(
        log.as_bytes(),
        0..log.len() as u64,
        false,
        &Failed::default(),
    );
    let end = log.len() as u64;
    let last = Wanted::Lines {
        range: end - 4..end,
        xml: false,
    };
    let pair = choice.reasons[0][0].clone();
    let wanted = [last.clone(), pair.clone(), last, pair];
    let shown = show(log.as_bytes(), &wanted, None, 300).unwrap();
    assert_eq!((&shown[0], &shown[1]), (&shown[2], &shown[3]));
    assert_eq!(shown[0], ["end"]);
    assert!(shown[1][0].ends_with("s1") && shown[1][1].ends_with("s2"));
}

#[test]
fn a_part_ends_where_it_says() {
    let limits = Failed::default();
    let of = |log: &str, end: u64| {
        let part = Part::read(log.as_bytes(), 0..end, false, &limits).unwrap();
        part.any.lines.back().unwrap().range.clone()
    };
    assert_eq!(of("one\ntwoX", 7), 4..7);
    assert_eq!(of("one\ntwoX\n", 7), 4..7);
    assert_eq!(of("one\ntwo\nmore", 7), 4..8);
    assert_eq!(of("one\ntwo", 7), 4..7);
    // Nothing more than the byte after it is read.
    let mut input = io::BufReader::with_capacity(1, "one\ntwoXYZ".as_bytes());
    Part::read(&mut input, 0..7, false, &limits).unwrap();
    let mut rest = String::new();
    input.read_to_string(&mut rest).unwrap();
    assert_eq!(rest, "YZ");
}

#[test]
fn a_warning_is_no_headline_of_its_own_output() {
    let told = |first: &str| {
        told_of(
            "plain\nwarning: w\n",
            first.into(),
            false,
            &Failed::default(),
        )
    };
    assert!(told("warning: w").starts_with("plain\n[no reason found; "));
    assert!(told("why").starts_with("why\nplain\n[no reason found; "));
}

#[test]
fn the_command_shows_the_part_and_what_is_left() {
    let of = |part| command("R", "suite", part);
    assert_eq!(
        of(5..65541),
        "`hgl-ai test log R --step suite --bytes 5-65541`"
    );
    assert_eq!(
        of(5..70000),
        "`hgl-ai test log R --step suite --bytes 5-65541` (a reply has 65536 bytes; the rest is 65541-70000)"
    );
}

#[test]
fn adjacent_comparisons_keep_their_own_lengths_after_masking() {
    let log = "  left: token=hidden\n right: b\n  left: c\n right: d\n";
    let message = told_of(log, "left: c".into(), false, &Failed::default());
    assert!(message.starts_with("  left: [redacted]\n right: b\n  left: c\n right: d\n[reasons 2, shown 2; parser 0; block lines 2,2;"), "{message}");
    let half = shorten(&message).unwrap();
    assert!(half.starts_with(
        "  left: [redacted]\n right: b\n[reasons 2, shown 1; parser 0; block lines 2;"
    ));
    assert!(
        shorten(&half)
            .unwrap()
            .contains("shown 1; parser 0; block lines 1;")
    );
}

#[test]
fn a_report_keeps_its_blocks_separate_from_the_parser_line() {
    let log = "<failure message=\"\nit is\">\nerror: so</failure>";
    let report = |first: &str| told_of(log, first.into(), true, &Failed::default());
    let plain = report("");
    assert!(plain.starts_with("it is\nerror: so\n[reasons 2, shown 2; parser 0; block lines 1,1;"));
    assert!(
        shorten(&plain)
            .unwrap()
            .starts_with("it is\n[reasons 2, shown 1; parser 0; block lines 1;")
    );
    let message = report("why");
    assert!(
        message
            .starts_with("why\nit is\nerror: so\n[reasons 2, shown 2; parser 1; block lines 1,1;")
    );
    let half = shorten(&message).unwrap();
    assert!(half.starts_with("why\nit is\n[reasons 2, shown 1; parser 1; block lines 1;"));
    let rest = shorten(&half).unwrap();
    assert_eq!(
        rest,
        "why\n[reasons 2, shown 0; parser 1; block lines -; left out: passed lines 0, warnings 0; output: LOG]"
    );
    assert_eq!(shorten(&rest), None);
}

#[test]
fn a_shortened_message_tells_what_it_still_shows() {
    let cases: String = (0..4)
        .map(|n| format!("error: e{n}\n --> a.rs:{n}:1\n"))
        .collect();
    let message = told_of(
        &format!("{cases}\nend"),
        "why".into(),
        false,
        &Failed::default(),
    );
    assert!(shorten(&message).unwrap().starts_with(
        "why\nerror: e0\n --> a.rs:0:1\nerror: e1\n --> a.rs:1:1\nerror: e2\n[reasons 4, shown 3; parser 1; block lines 2,2,1;"
    ));
    let message = "why\na\nb\nc\n[no reason found; lines before these 2; output: LOG]";
    let want = "why\nc\n[no reason found; lines before these 4; output: LOG]";
    assert_eq!(shorten(message).unwrap(), want);
    assert_eq!(first_line(want).unwrap(), "why");
}

/// hgl-ai#8089: a passed case with its time is left out like one without.
#[test]
fn a_passed_case_with_its_time_is_not_among_the_last_lines() {
    let told = told("error[E1]: a\ntest a ... ok\ntest b ... ok <1.234s>\nend\n");
    assert!(
        told.starts_with("error[E1]: a\n[the last lines]\nend\n[reasons 1,"),
        "{told}"
    );
    assert!(told.contains("left out: passed lines 2,"), "{told}");
}
