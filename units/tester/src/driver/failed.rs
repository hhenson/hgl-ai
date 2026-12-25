//! What a failed step tells whoever reads its result: each failed test with the end of its
//! output, or else the step's own last lines (hgl-ai#4205).
use std::collections::BTreeMap;
use std::ops::Range;
use std::path::Path;

use super::step::Completion;
use super::{Options, read_log};
use crate::config::Failed;
use crate::parse::{self, Outcome, TestCase};

/// Name the failed tests of a failed step, whatever its recipe says of its output. One that
/// names none counts as one failure under the step's own name: 0 would say that none failed.
pub(super) fn tell(opts: &Options, log: &Path, done: &mut Completion) {
    let (row, parsed) = (&done.summary, &mut done.parsed);
    // Without a name in the row, the file is not this result's output.
    let text = row.log.as_ref().map(|_| read_log(log)).unwrap_or_default();
    if !parsed.has_failed()
        && let Some(found) = failed_in_child(&text, &done.child_ranges, opts.times)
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
        parsed.tests.push(TestCase {
            xml_id: None,
            name: row.name.clone(),
            outcome: Outcome::Fail,
            message: match row.log {
                Some(_) => format!("{why}; its output names no failed test"),
                None => format!("{why}; its output was not saved"),
            },
            start: 0,
            end: text.len() as u64,
            source: None,
            group: None,
        });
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
            None => show(&opts.failed, &text, tests),
            Some(report) => show(&opts.failed, &read_log(&opts.log_dir.join(report)), tests),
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

/// Parse failed tests from only the child-output ranges of `text`, mapping any
/// offsets back to `text` so supervisor stop/limit diagnostics never pollute
/// parsed failure messages or byte ranges.
fn failed_in_child(text: &[u8], ranges: &[Range<u64>], times: u32) -> Option<parse::Parsed> {
    if ranges.is_empty() {
        return None;
    }
    let mut contiguous_end = 0u64;
    let mut contiguous = true;
    for r in ranges {
        if r.start != contiguous_end {
            contiguous = false;
            break;
        }
        contiguous_end = r.end;
    }
    if contiguous {
        let end = text.len().min(contiguous_end as usize);
        return parse::failed_tests(&text[..end], times);
    }
    let mut joined = Vec::new();
    let mut map: Vec<(u64, u64, u64)> = Vec::with_capacity(ranges.len());
    for r in ranges {
        let start = text.len().min(r.start as usize);
        let end = text.len().min(r.end as usize).max(start);
        if start == end {
            continue;
        }
        if !joined.is_empty() && !joined.ends_with(b"\n") {
            joined.push(b'\n');
        }
        let mapped_start = joined.len() as u64;
        let slice = &text[start..end];
        joined.extend_from_slice(slice);
        map.push((mapped_start, start as u64, slice.len() as u64));
    }
    let mut found = parse::failed_tests(&joined, times)?;
    for test in &mut found.tests {
        let start = map
            .iter()
            .copied()
            .find(|&(s, _, l)| test.start >= s && test.start < s + l);
        if let Some((s_start, o_start, len)) = start {
            test.start = o_start + (test.start - s_start).min(len);
        }
        let end = map.iter().copied().rev().find(|&(s, _, _)| test.end > s);
        if let Some((s_start, o_start, len)) = end {
            test.end = o_start + (test.end - s_start).min(len);
        }
    }
    Some(found)
}
