//! What a failed step tells whoever reads its result: each failed test with its reason and
//! the end of its output, or else those of the step itself (hgl-ai#4205, hgl-ai#7234).
use std::collections::BTreeMap;
use std::ops::Range;
use std::path::Path;

use super::step::Completion;
use super::{Options, read_log};
use crate::config::Failed;
use crate::parse::{self, Outcome, TestCase};
use crate::reason;

/// The one failure of a step that names no failed test, under the step's own name. `output`
/// is its part of the step's log.
pub(super) fn of_step(step: &str, message: String, output: Range<u64>) -> TestCase {
    TestCase {
        xml_id: None,
        name: step.to_owned(),
        outcome: Outcome::Fail,
        message,
        start: output.start,
        end: output.end,
        source: None,
        group: None,
    }
}

/// Name the failed tests of a failed step, whatever its recipe says of its output. One that
/// names none counts as one failure under the step's own name: 0 would say that none failed.
pub(super) fn tell(opts: &Options, log: &Path, done: &mut Completion) {
    tell_with(opts, log, done, read_log);
}

fn tell_with(opts: &Options, log: &Path, done: &mut Completion, read: impl Fn(&Path) -> Vec<u8>) {
    let (row, parsed) = (&done.summary, &mut done.parsed);
    // Without a name in the row, the file is not this result's output.
    let saved = std::cell::OnceCell::new();
    let text = || {
        saved
            .get_or_init(|| row.log.as_ref().map(|_| read(log)).unwrap_or_default())
            .as_slice()
    };
    if !parsed.has_failed()
        && let Some(found) = failed_in_child(text(), &done.child_ranges, opts.times)
    {
        parsed.tests = found.tests;
        parsed.unnamed = found.unnamed;
    }
    if !parsed.has_failed() {
        let why = match (&row.reason, row.exit) {
            (Some(why), _) => why.clone(),
            (None, Some(exit)) => format!("exit {exit}"),
            (None, None) => "failed".into(),
        };
        let message = match row.log {
            Some(_) => format!("{why}; its output names no failed test"),
            None => format!("{why}; its output was not saved"),
        };
        let output = 0..text().len() as u64;
        parsed.tests.push(of_step(&row.name, message, output));
        // One of those that a tool only counted is this one.
        parsed.made_up_failure = parsed.unnamed.1 == 0;
        parsed.unnamed.1 = parsed.unnamed.1.saturating_sub(1);
    }
    let mut by_file: BTreeMap<Option<String>, Vec<&mut TestCase>> = BTreeMap::new();
    let failed = parsed.tests.iter_mut();
    for test in failed
        .filter(|t| t.outcome == Outcome::Fail)
        .take(opts.failed.failed_tests as usize)
    {
        by_file.entry(test.source.clone()).or_default().push(test);
    }
    let run = if opts.run.is_empty() {
        "RUN"
    } else {
        &opts.run
    };
    for (source, tests) in by_file {
        match source {
            None => show(&opts.failed, text(), tests, run, &row.name, false),
            Some(report) => {
                let text = read(&opts.log_dir.join(&report));
                // A shell takes it as it is, whatever the report's name.
                let file = crate::log::report_reference(&report);
                show(&opts.failed, &text, tests, run, &file, true);
            }
        }
    }
}

/// Put why each test failed and the end of its part of `text` in its message. `file` is
/// what the log command calls `text`.
fn show(
    limits: &Failed,
    text: &[u8],
    tests: Vec<&mut TestCase>,
    run: &str,
    file: &str,
    report: bool,
) {
    let choices: Vec<_> = tests
        .iter()
        .map(|t| reason::choose(text, t.start..t.end, report, limits))
        .collect();
    let wanted: Vec<_> = choices.iter().flat_map(|c| c.wanted().cloned()).collect();
    let width = limits.failed_line_bytes as usize;
    let Ok(shown) = reason::show(text, &wanted, None, width) else {
        return;
    };
    let mut shown = shown.into_iter();
    for (test, choice) in tests.into_iter().zip(choices) {
        let first = reason::plain(test.message.lines().next().unwrap_or_default());
        let first = crate::redact::cut(first, width);
        let command = reason::command(run, file, test.start..test.end);
        test.message = choice.message(first, &mut shown, &command);
    }
}

/// Parse failed tests from only the child-output ranges of `text`, keeping each
/// slice bounded so open failure sections never span supervisor diagnostics.
fn failed_in_child(text: &[u8], ranges: &[Range<u64>], times: u32) -> Option<parse::Parsed> {
    let slices: Vec<(u64, &[u8])> = ranges
        .iter()
        .filter_map(|r| {
            let start = text.len().min(r.start as usize);
            let end = text.len().min(r.end as usize).max(start);
            (start < end).then_some((start as u64, &text[start..end]))
        })
        .collect();
    if slices.is_empty() {
        return None;
    }
    parse::failed_tests_in_slices(&slices, times)
}

#[test]
fn reporting_reads_only_the_logs_it_uses() {
    use crate::build::{StepStatus, StepSummary};
    use crate::parse::{Parsed, Reports};
    use crate::recipe::ParserKind;
    use std::cell::RefCell;

    let opts = Options::default();
    let log = Path::new("suite.log");
    let report = "artifacts/suite/result.xml";
    let xml = br#"<testsuite><testcase name="report"><failure>report failure</failure></testcase></testsuite>"#;
    let raw = b"password=hunter2\nlast line\n";
    let mut parsed = parse::parse(
        ParserKind::Junit,
        b"",
        None,
        &Reports {
            files: vec![(report.into(), xml)],
        },
    );
    let report_case = parsed.tests.pop().unwrap();
    let mut row = StepSummary::new("suite", StepStatus::Fail);
    row.log = Some("suite.log".into());
    for (with_report, with_inline, log_reads) in
        [(true, false, 0), (false, false, 1), (true, true, 1)]
    {
        let mut done = Completion {
            summary: row.clone(),
            parsed: Parsed::default(),
            unreachable: false,
            host_oom: false,
            output_incomplete: false,
            blocked: false,
            child_ranges: std::iter::once(0..raw.len() as u64).collect(),
        };
        if with_report {
            done.parsed.tests.push(report_case.clone());
        }
        if with_inline {
            done.parsed.tests.push(TestCase {
                name: "inline".into(),
                start: 0,
                end: raw.len() as u64,
                source: None,
                ..report_case.clone()
            });
        }
        let reads = RefCell::new(Vec::new());
        tell_with(&opts, log, &mut done, |path| {
            reads.borrow_mut().push(path.to_path_buf());
            if path == log {
                raw.to_vec()
            } else {
                xml.to_vec()
            }
        });
        let reads = reads.into_inner();
        assert_eq!(
            reads.iter().filter(|path| path.as_path() == log).count(),
            log_reads
        );
        assert_eq!(reads.len(), log_reads + usize::from(with_report));
        if with_report {
            assert!(reads.contains(&opts.log_dir.join(report)));
            let test = &done.parsed.tests[0];
            assert_eq!((test.start, test.end), (report_case.start, report_case.end));
            assert_eq!(test.source.as_deref(), Some(report));
            assert!(test.message.contains("report failure"));
        }
        if !with_report || with_inline {
            let test = done.parsed.tests.last().unwrap();
            assert_eq!((test.start, test.end), (0, raw.len() as u64));
            assert!(test.message.contains("[redacted]"));
            assert!(test.message.contains("\nlast line\n[no reason found;"));
            assert!(!test.message.contains("hunter2"));
        }
    }
}

#[test]
fn the_complete_failure_including_block_lengths_fits_one_reply() {
    let limits = Failed {
        failed_lines: 1000,
        ..Default::default()
    };
    let line = format!("error: {}\n", "x".repeat(78));
    let log = line.repeat(750);
    let mut test = of_step("suite", String::new(), 0..log.len() as u64);
    show(
        &limits,
        log.as_bytes(),
        vec![&mut test],
        "RUN",
        "suite",
        false,
    );

    let message = &test.message;
    assert!(message.len() <= 64 << 10, "{} bytes", message.len());
    let (body, footer) = message.rsplit_once('\n').unwrap();
    let count = body.lines().count();
    assert!((1..750).contains(&count));
    assert_eq!(body, line.repeat(count).trim_end());
    assert_eq!(
        footer,
        format!(
            "[reasons 750, shown {count}; parser 0; block lines {}; left out: passed lines 0, warnings 0; output: `hgl-ai test log RUN --step suite --bytes 0-64500`]",
            vec!["1"; count].join(",")
        )
    );
    assert!(message.len() + line.len() + 2 > 64 << 10);
}
