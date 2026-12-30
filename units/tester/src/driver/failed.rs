//! What a failed step tells whoever reads its result: each failed test with the end of its
//! output, or else the step's own last lines (hgl-ai#4205).
use std::collections::BTreeMap;
use std::ops::Range;
use std::path::Path;

use super::step::Completion;
use super::{Options, read_log};
use crate::config::Failed;
use crate::parse::{self, Outcome, TestCase};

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
    for (source, tests) in by_file {
        match source {
            None => show(&opts.failed, text(), tests),
            Some(report) => show(&opts.failed, &read(&opts.log_dir.join(report)), tests),
        }
    }
}

/// Put the end of each test's part of `text` below its message.
fn show(limits: &Failed, text: &[u8], tests: Vec<&mut TestCase>) {
    let parts: Vec<_> = tests
        .iter()
        .map(|t| last_lines(text, t.start as usize..t.end as usize, limits.failed_lines))
        .collect();
    let ranges: Vec<_> = parts
        .iter()
        .map(|(r, _)| r.start as u64..r.end as u64)
        .collect();
    let Ok(shown) = crate::log::redacted_ranges(text, &ranges) else {
        return;
    };
    let width = limits.failed_line_bytes as usize;
    let line = |s: &str| {
        let plain = parse::strip_ansi(s.trim_end());
        crate::redact::cut(crate::redact::lines(&plain), width)
    };
    for ((test, (_, before)), shown) in tests.into_iter().zip(parts).zip(shown) {
        let end: Vec<_> = String::from_utf8_lossy(&shown).lines().map(line).collect();
        let first = line(test.message.lines().next().unwrap_or_default());
        let known = first.is_empty() || end.iter().any(|l| l.trim() == first.trim());
        let mut message: Vec<_> = (!known).then_some(first).into_iter().collect();
        if before > 0 {
            message.push(format!("[{before} lines before these]"));
        }
        message.extend(end);
        test.message = message.join("\n");
    }
}

/// The last lines of a part of `text` without the blank ones at its end, at most what one
/// log reply carries, and how many lines of the part are before them.
fn last_lines(text: &[u8], part: Range<usize>, lines: u32) -> (Range<usize>, usize) {
    let from = part.start.min(text.len());
    let part = &text[from..part.end.clamp(from, text.len())];
    let end = part.iter().rposition(|b| !b.is_ascii_whitespace());
    let part = &part[..end.map_or(0, |last| last + 1)];
    let mut breaks = part.iter().enumerate().rev().filter(|(_, b)| **b == b'\n');
    let start = breaks.nth(lines as usize - 1).map_or(0, |(at, _)| at + 1);
    let start = start.max(part.len().saturating_sub(crate::log::MAX as usize));
    let before = part[..start].iter().filter(|b| **b == b'\n').count();
    (from + start..from + part.len(), before)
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
            assert!(test.message.ends_with("last line"));
            assert!(!test.message.contains("hunter2"));
        }
    }
}
