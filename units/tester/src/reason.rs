//! Which lines of a failed test's output say why it failed (hgl-ai#7234). Pure, on the raw
//! text: it chooses byte ranges, the caller masks those in their log, and [`render`] lays
//! out what is left.
use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;

use crate::config::Failed;
use crate::parse::{self, CARGO_ECHO, HGL_PROGRESS};

/// The most lines of one block, its first included.
const BLOCK: usize = 8;
/// What each block gives before any gives more.
const FIRST: usize = 2;
/// The most that one test shows, and one range of a log reply.
const MAX: usize = crate::log::MAX as usize;
const CLOSING: &str = "[reasons ";

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("reason pattern")
}

/// A failed case of `hgl test`: its indented lines are its details.
static CASE: LazyLock<Regex> = LazyLock::new(|| regex(r"^FAILED\s+(?:rejection|executable)\s+\S"));
/// These begin a block wherever they are. Each is at the start of its line, so that no line
/// of quoted source begins one.
static START: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        &[
            // cargo test
            r"^thread '.*' (?:\(\d+\) )?panicked at ",
            // hgl
            r"^[^\s:{][^:]*\.hgl:\d+:\d+: ",
            // C++, CMake, ninja
            r"^[^\s{][^|│]*?: (?:fatal )?error(?: [A-Z]+\d+)?: ",
            r"^[^\s{].*undefined reference to ",
            r"^FAILED: ",
            r"^CMake Error",
            // Catch2, doctest
            r"^\S.*(?::\d+|\(\d+\)): FAILED:",
            r"^\S.*(?::\d+|\(\d+\)): (?:FATAL )?ERROR: ",
            r"^\S.*ERROR: .* is NOT correct!",
        ]
        .join("|"),
    )
});
static ERROR: LazyLock<Regex> = LazyLock::new(|| regex(r"^error(?:\[[^\]]+\])?: (?P<msg>.+)$"));
/// These begin a block only outside another one: in a panic's block they are its text.
static SOFT: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^assertion (?:failed|`)|^\s*(?:left|right): |^E   "));
static PYTHON: LazyLock<Regex> = LazyLock::new(|| regex(r"^[\w.]*(?:Error|Exception)(?:: .*)?$"));
/// What stands between two tracebacks, where the later one has the reason.
static CHAINED: LazyLock<Regex> = LazyLock::new(|| {
    regex("^(?:During handling of the above exception|The above exception was the direct cause)")
});
static WARNING: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"^warning(?:\[[^\]]+\])?: |^[^\s{][^|│]*?: warning(?: [A-Z]+\d+)?: |^CMake (?:Deprecation )?Warning",
    )
});
/// A line of the message above it: indented, quoted source, or a compiler's note.
static BELOW: LazyLock<Regex> = LazyLock::new(|| regex(r"^\s|^\d+ *[|│]|^\S+: note: "));
static PASSED: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"^passed\s+(?:rejection|executable)\s|^test .+ \.\.\. ok$|^\s*\d+/\d+ Test +#\d+: .* Passed |^\S+::\S+ PASSED\b",
    )
});
static NOT_RUN: LazyLock<Regex> = LazyLock::new(|| regex(r"^not run\s+(?:rejection|executable)\s"));
/// Progress and timing lines of cargo, ninja, make and ctest.
static PROGRESS: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"^\s+(?:Compiling|Checking|Building|Finished|Running|Fresh|Downloading|Downloaded|Updating|Locking|Blocking) |^\[ *\d+(?:/\d+|%)\] |^\s+Start +\d+: |^Total Test time|^(?:real|user|sys)\s+[\d.]+",
    )
});

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Plain,
    Blank,
    Passed,
    Warning,
    Progress,
}

/// One part of a log, read for its reasons.
struct Part {
    /// Each line in the whole text, without its line break.
    lines: Vec<(Range<usize>, Class)>,
    blocks: Vec<Range<usize>>,
    warnings: usize,
}

impl Part {
    fn read(text: &[u8], part: Range<u64>) -> Self {
        let from = (part.start as usize).min(text.len());
        let part = &text[from..(part.end as usize).clamp(from, text.len())];
        let all = parse::lines(part);
        let mut lines = Vec::with_capacity(all.len());
        let mut blocks: Vec<Range<usize>> = Vec::new();
        let mut warnings = 0;
        // Whether the last block goes on, and whether it is a case of `hgl test`.
        let mut open: Option<bool> = None;
        let mut in_warning = false;
        for (i, line) in all.iter().enumerate() {
            let t = line.text.as_ref();
            let blank = t.trim().is_empty();
            in_warning &= blank || BELOW.is_match(t);
            let class = if blank {
                // The one below a warning goes with it.
                match std::mem::take(&mut in_warning) {
                    true => Class::Warning,
                    false => Class::Blank,
                }
            } else if in_warning {
                Class::Warning
            } else if WARNING.is_match(t) {
                in_warning = true;
                warnings += 1;
                Class::Warning
            } else if PASSED.is_match(t) {
                Class::Passed
            } else if HGL_PROGRESS.is_match(t) || PROGRESS.is_match(t) {
                Class::Progress
            } else {
                Class::Plain
            };
            lines.push((from + line.start as usize..from + line.end as usize, class));
            if class != Class::Plain || NOT_RUN.is_match(t) {
                open = None;
                continue;
            }
            let case = CASE.is_match(t);
            if case || starts(t) {
                blocks.push(i..i + 1);
                open = Some(case);
                continue;
            }
            if let (Some(case), Some(block)) = (open, blocks.last_mut())
                && block.len() < BLOCK
                && (!case || t.starts_with(char::is_whitespace))
            {
                block.end = i + 1;
                continue;
            }
            open = None;
            let chained = || {
                let mut below = all[i + 1..].iter().filter(|l| !l.text.trim().is_empty());
                below.next().is_some_and(|l| CHAINED.is_match(&l.text))
            };
            if SOFT.is_match(t) || PYTHON.is_match(t) && !chained() {
                blocks.push(i..i + 1);
                open = Some(false);
            }
        }
        Self {
            lines,
            blocks,
            warnings,
        }
    }

    fn cost(&self, line: usize, limits: &Failed) -> usize {
        self.lines[line]
            .0
            .len()
            .min(limits.failed_line_bytes as usize)
            + 1
    }

    /// The last `count` lines that `keep`, in the order of the log.
    fn last(
        &self,
        count: usize,
        bytes: usize,
        limits: &Failed,
        keep: impl Fn(usize) -> bool,
    ) -> Vec<usize> {
        let mut left = bytes;
        let mut last: Vec<_> = (0..self.lines.len())
            .rev()
            .filter(|&i| keep(i))
            .take(count)
            .take_while(|&i| {
                let cost = self.cost(i, limits);
                let fits = cost <= left;
                left = left.saturating_sub(cost);
                fits
            })
            .collect();
        last.reverse();
        last
    }

    fn ranges(&self, text: &[u8], lines: impl IntoIterator<Item = usize>) -> Vec<Range<u64>> {
        let mut out: Vec<Range<u64>> = Vec::new();
        for i in lines {
            let line = &self.lines[i].0;
            // With its line break: a path is made relative in whole lines only.
            let end = line.end + usize::from(text.get(line.end) == Some(&b'\n'));
            let (start, end) = (line.start as u64, end as u64);
            match out.last_mut() {
                Some(r) if r.end == start && end - r.start <= MAX as u64 => r.end = end,
                _ => out.push(start..end),
            }
        }
        out
    }
}

fn starts(t: &str) -> bool {
    match ERROR.captures(t) {
        Some(c) => !CARGO_ECHO.is_match(c["msg"].trim()),
        None => START.is_match(t),
    }
}

/// How many lines each block shows. `costs` has the bytes of each line of each block.
fn share(costs: &[Vec<usize>], mut lines: usize, bytes: &mut usize) -> Vec<usize> {
    let mut shown = vec![0; costs.len()];
    for most in [FIRST, BLOCK] {
        for (shown, block) in shown.iter_mut().zip(costs) {
            while *shown < block.len().min(most) && lines > 0 && block[*shown] <= *bytes {
                *bytes -= block[*shown];
                lines -= 1;
                *shown += 1;
            }
        }
    }
    shown
}

/// A quarter of a test's lines are its last ones, the others are for the reasons.
fn split(limits: &Failed) -> (usize, usize) {
    let all = limits.failed_lines as usize;
    (all - all / 4, all / 4)
}

/// What to show of one failed test.
pub(crate) struct Choice {
    /// Ranges of whole lines, each at most one log reply unless it is one line.
    pub reasons: Vec<Range<u64>>,
    /// The last lines, without those of `reasons`.
    pub last: Vec<Range<u64>>,
    blocks: usize,
    blocks_shown: usize,
    before: usize,
    passed: usize,
    warnings: usize,
}

pub(crate) fn choose(text: &[u8], part: Range<u64>, limits: &Failed) -> Choice {
    let part = Part::read(text, part);
    let (most, tail) = split(limits);
    let mut bytes = MAX;
    let costs: Vec<Vec<_>> = part
        .blocks
        .iter()
        .map(|b| b.clone().map(|i| part.cost(i, limits)).collect())
        .collect();
    let shares = share(&costs, most, &mut bytes);
    let shown: Vec<_> = part
        .blocks
        .iter()
        .zip(&shares)
        .flat_map(|(block, n)| block.start..block.start + n)
        .collect();
    let class = |i: usize| part.lines[i].1;
    let mut before = 0;
    let last = if part.blocks.is_empty() {
        let end = (0..part.lines.len())
            .rev()
            .find(|&i| class(i) != Class::Blank)
            .map_or(0, |i| i + 1);
        // Where all is a warning, that is what there is to show.
        let all = (0..end).all(|i| matches!(class(i), Class::Warning | Class::Blank));
        let last = part.last(limits.failed_lines as usize, bytes, limits, |i| {
            i < end && (all || class(i) != Class::Warning)
        });
        before = last.first().copied().unwrap_or(end);
        last
    } else {
        part.last(tail, bytes, limits, |i| {
            class(i) == Class::Plain && shown.binary_search(&i).is_err()
        })
    };
    Choice {
        blocks: part.blocks.len(),
        blocks_shown: shares.iter().filter(|n| **n > 0).count(),
        before,
        passed: part.lines.iter().filter(|l| l.1 == Class::Passed).count(),
        warnings: part.warnings,
        reasons: part.ranges(text, shown),
        last: part.ranges(text, last),
    }
}

/// The reasons of several parts of one text, within the lines that one test has for them.
pub(crate) fn pooled(
    text: &[u8],
    parts: impl IntoIterator<Item = Range<u64>>,
    limits: &Failed,
) -> Vec<Range<u64>> {
    let parts: Vec<_> = parts.into_iter().map(|p| Part::read(text, p)).collect();
    let blocks: Vec<_> = parts
        .iter()
        .flat_map(|p| p.blocks.iter().map(move |b| (p, b.clone())))
        .collect();
    let costs: Vec<Vec<_>> = blocks
        .iter()
        .map(|(p, b)| b.clone().map(|i| p.cost(i, limits)).collect())
        .collect();
    let shares = share(&costs, split(limits).0, &mut { MAX });
    let shown = blocks.iter().zip(shares);
    shown
        .flat_map(|((p, b), n)| p.ranges(text, b.start..b.start + n))
        .collect()
}

impl Choice {
    /// Put the message together. `first` is the reason that the parser read, and `command`
    /// shows the whole log.
    pub(crate) fn message(
        &self,
        first: String,
        reasons: Vec<String>,
        last: Vec<String>,
        command: &str,
    ) -> String {
        let known = |l: &String| l.trim() == first.trim();
        // The panic of a test that ran `hgl test` can begin with a case that passed.
        let noise = self.blocks > 0 && (PASSED.is_match(&first) || WARNING.is_match(&first));
        let known = first.is_empty() || noise || reasons.iter().chain(&last).any(known);
        let mut message: Vec<_> = (!known).then_some(first).into_iter().collect();
        if self.blocks == 0 {
            let mut left = Vec::new();
            if self.before > 0 {
                left.push(format!("{} lines before these", self.before));
            }
            if self.warnings > 0 {
                left.push(format!("warnings are left out: {}", self.warnings));
            }
            if !left.is_empty() {
                message.push(format!("[{}]", left.join(", ")));
            }
            message.extend(last);
            return message.join("\n");
        }
        message.extend(reasons);
        if !last.is_empty() {
            message.push("[the last lines]".into());
            message.extend(last);
        }
        message.push(format!(
            "{CLOSING}{}, shown {}; left out: passed lines {}, warnings {}; whole log: {command}]",
            self.blocks, self.blocks_shown, self.passed, self.warnings
        ));
        message.join("\n")
    }
}

/// The line that closes the reasons of a message, once some of them were taken away. None
/// for any other line.
pub(crate) fn shortened(line: &str) -> Option<String> {
    let counts = line.strip_prefix(CLOSING)?;
    let note = "shortened to fit; ";
    Some(match counts.starts_with(note) {
        true => line.to_owned(),
        false => format!("{CLOSING}{note}{counts}"),
    })
}

/// Lay out the masked bytes of ranges: plain lines, each at most `width` bytes.
pub(crate) fn render(masked: &[Vec<u8>], width: usize) -> Vec<String> {
    let mut lines: Vec<String> = masked
        .iter()
        .flat_map(|part| {
            let part = String::from_utf8_lossy(part);
            part.lines().map(plain).collect::<Vec<_>>()
        })
        .collect();
    for i in 1..lines.len() {
        if let Some((left, right)) = difference(&lines[i - 1], &lines[i], width) {
            (lines[i - 1], lines[i]) = (left, right);
        }
    }
    lines
        .into_iter()
        .map(|l| crate::redact::cut(l, width))
        .collect()
}

pub(crate) fn plain(line: &str) -> String {
    crate::redact::lines(&parse::strip_ansi(line.trim_end()))
}

/// Of a `left:` and its `right:` that are too long, the part around the first difference.
fn difference(left: &str, right: &str, width: usize) -> Option<(String, String)> {
    if left.len().max(right.len()) <= width {
        return None;
    }
    let l = left.trim_start().strip_prefix("left: ")?;
    let r = right.trim_start().strip_prefix("right: ")?;
    let mut same = l.chars().zip(r.chars()).take_while(|(a, b)| a == b);
    let (at, chars) = same.try_fold((0, 0), |(at, n), (c, _)| Some((at + c.len_utf8(), n + 1)))?;
    if at == l.len() && at == r.len() {
        return None;
    }
    let around = |label: &str, value: &str| {
        let head = format!("{label} [differs at {}] ", chars + 1);
        // Both ends can have a mark of three bytes.
        let room = width.saturating_sub(head.len() + 6);
        let mut start = at.saturating_sub(room / 3);
        while !value.is_char_boundary(start) {
            start += 1;
        }
        let mut end = (start + room).min(value.len());
        while !value.is_char_boundary(end) {
            end -= 1;
        }
        let before = if start > 0 { "…" } else { "" };
        let after = if end < value.len() { "…" } else { "" };
        format!("{head}{before}{}{after}", &value[start..end.max(start)])
    };
    Some((around("  left:", l), around(" right:", r)))
}

#[cfg(test)]
#[path = "reason_tests.rs"]
mod tests;
