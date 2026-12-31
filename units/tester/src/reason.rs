//! Which lines of a failed test's output say why it failed (hgl-ai#7234). It chooses byte
//! ranges in one pass that keeps no more lines than can be shown. The caller masks those
//! ranges in their log, and [`render`] lays out what is left.
use std::collections::VecDeque;
use std::io::{self, BufRead, Read};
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
const MAX: u64 = crate::log::MAX;
/// What is read of a line to tell what it is. In a report also the ends of its texts count.
const READ: u64 = 64 << 10;
const READ_REPORT: u64 = crate::log::MAX_REDACTION_LINE;
const LAST: &str = "[the last lines]";

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("reason pattern")
}

/// A failed case of `hgl test`: its indented lines are its details.
static CASE: LazyLock<Regex> = LazyLock::new(|| regex(r"^FAILED\s+(?:rejection|executable)\s+\S"));
static PANIC: LazyLock<Regex> = LazyLock::new(|| regex(r"^thread '.*' (?:\(\d+\) )?panicked at "));
/// These begin a block wherever they are. Each is at the start of its line, so that no line
/// of quoted source begins one.
static START: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        &[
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
            r"^(?:\S.*)?ERROR: .* is NOT correct!",
        ]
        .join("|"),
    )
});
static ERROR: LazyLock<Regex> = LazyLock::new(|| regex(r"^error(?:\[[^\]]+\])?: (?P<msg>.+)$"));
static ASSERTION: LazyLock<Regex> = LazyLock::new(|| regex(r"^assertion (?:failed|`)"));
static PYTHON: LazyLock<Regex> = LazyLock::new(|| regex(r"^[\w.]*(?:Error|Exception)(?:: .*)?$"));
/// The elements of JUnit and Catch2 reports. Another tag is text, as in a `CDATA` section.
const NAMES: &str = "testsuites?|testcase|failure|error|skipped|system-out|system-err|\
    properties|property|Catch2TestRun|TestCase|Section|Expression|Original|Expanded|Info|\
    Warning|Failure|Exception|FatalErrorCondition|OverallResults?|OverallResultsCases";
const ATTRIBUTES: &str = r#"(?:[^<>"']|"[^"]*"|'[^']*')*"#;
/// The start tag of a failure. Without its `>` it goes on in the next line.
static ELEMENT: LazyLock<Regex> = LazyLock::new(|| {
    regex(&format!(
        r#"<(?:(?i:failure|error)|(?P<whole>Expression success="false")|Exception|FatalErrorCondition)(?:(?:[\s/]{ATTRIBUTES})?(?P<end>>)|\s)"#
    ))
});
static MESSAGE: LazyLock<Regex> =
    LazyLock::new(|| regex(r#"\smessage=(?:"(?P<a>[^"]*)|'(?P<b>[^']*))"#));
/// What is before and after the text of a report's line.
static BEFORE: LazyLock<Regex> = LazyLock::new(|| {
    regex(&format!(
        r"^(?:\s*<(?:!\[CDATA\[|\?xml{ATTRIBUTES}>|/?(?:{NAMES})(?:[\s/]{ATTRIBUTES})?>))+"
    ))
});
static AFTER: LazyLock<Regex> = LazyLock::new(|| regex(&format!(r"\]\]>|</(?:{NAMES})\s*>")));
static FAILURE_END: LazyLock<Regex> = LazyLock::new(|| regex(r"</(?i:failure|error)\s*>"));
/// What stands between two tracebacks, where the later one has the reason.
static CHAINED: LazyLock<Regex> = LazyLock::new(|| {
    regex("^(?:During handling of the above exception|The above exception was the direct cause)")
});
static WARNING: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"^warning(?:\[[^\]]+\])?: |^[^\s{][^|│]*?: warning(?: [A-Z]+\d+)?: |^CMake (?:Deprecation )?Warning",
    )
});
/// What a compiler prints below its warning: quoted source, marks, places and notes.
static SOURCE: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"^\s*\d* *[|│┌╭├└╰·]|^\s+= |^\s*(?:-->|:::) |^\s+[\^~][\^~ ]*$|^\S+: note: ")
});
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

/// What a line begins.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Start {
    Case,
    Panic,
    Assertion,
    Left,
    Right,
    /// `E   ` of pytest.
    Raised,
    Python,
    Other,
}

impl Start {
    fn of(t: &str) -> Option<Self> {
        let value = t.trim_start();
        Some(if CASE.is_match(t) {
            Self::Case
        } else if PANIC.is_match(t) {
            Self::Panic
        } else if ERROR.is_match(t) || START.is_match(t) {
            Self::Other
        } else if ASSERTION.is_match(t) {
            Self::Assertion
        } else if value.starts_with("left: ") {
            Self::Left
        } else if value.starts_with("right: ") {
            Self::Right
        } else if t.starts_with("E   ") {
            Self::Raised
        } else if PYTHON.is_match(t) {
            Self::Python
        } else {
            return None;
        })
    }
}

/// The block that the next line can belong to.
struct Open {
    start: Start,
    lines: usize,
    left: bool,
    right: bool,
}

impl Open {
    fn new(start: Start) -> Self {
        Self {
            start,
            lines: 1,
            left: start == Start::Left,
            right: start == Start::Right,
        }
    }

    /// Whether a line is a detail of this block, also where it could begin its own.
    fn has(&self, t: &str, start: Option<Start>) -> bool {
        if self.start == Start::Case {
            return t.starts_with(char::is_whitespace);
        }
        let Some(start) = start else { return true };
        let compares = matches!(self.start, Start::Panic | Start::Assertion);
        match start {
            Start::Case | Start::Panic | Start::Other => false,
            // The message of a panic is the line below it.
            Start::Assertion | Start::Python => self.start == Start::Panic && self.lines == 1,
            Start::Left => compares && !self.left && !self.right,
            Start::Right => (compares || self.start == Start::Left) && !self.right,
            Start::Raised => self.start == Start::Raised,
        }
    }
}

/// The warning that the next line can belong to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Warning {
    None,
    Compiler,
    /// Its text is indented, below the place.
    CMake,
}

#[derive(Clone)]
struct Line {
    /// Its number in the part.
    at: usize,
    /// With its line break, or the text that it has in a report.
    range: Range<u64>,
    start: Option<Start>,
}

impl Line {
    /// The most bytes that it shows.
    fn cost(&self, limits: &Failed) -> u64 {
        (self.range.end - self.range.start).min(limits.failed_line_bytes.into()) + 1
    }
}

/// The last lines of a part, at most `most` of them.
struct Ring {
    lines: VecDeque<Line>,
    most: usize,
}

impl Ring {
    fn new(most: usize) -> Self {
        Self {
            lines: VecDeque::new(),
            most,
        }
    }

    fn push(&mut self, line: Line) {
        self.lines.push_back(line);
        if self.lines.len() > self.most {
            self.lines.pop_front();
        }
    }

    /// The last `count` lines that `keep` and that fit.
    fn last(
        &self,
        count: usize,
        mut bytes: u64,
        limits: &Failed,
        keep: impl Fn(&Line) -> bool,
    ) -> Vec<Line> {
        let lines = self.lines.iter().rev().filter(|l| keep(l)).take(count);
        let mut last: Vec<_> = lines
            .take_while(|l| {
                let cost = l.cost(limits);
                let fits = cost <= bytes;
                bytes = bytes.saturating_sub(cost);
                fits
            })
            .cloned()
            .collect();
        last.reverse();
        last
    }
}

/// One part of a log, read for its reasons. It holds what can be shown and counts the rest.
struct Part {
    /// The first blocks: each that is shown has a line of the test's.
    blocks: Vec<Vec<Line>>,
    most: usize,
    found: usize,
    /// The last lines that are no noise.
    plain: Ring,
    /// The last lines without warnings, up to the last one that is not blank.
    any: Ring,
    blanks: Ring,
    lines: usize,
    passed: usize,
    warnings: usize,
    open: Option<Open>,
    warning: Warning,
    /// Whether the last block is a Python error with nothing after it.
    raised: bool,
}

impl Part {
    /// `input` starts at the part's first byte and can go on after its last.
    fn read(
        input: impl BufRead,
        part: Range<u64>,
        report: bool,
        limits: &Failed,
    ) -> io::Result<Self> {
        let (most, tail) = split(limits);
        let mut out = Self {
            blocks: Vec::new(),
            most,
            found: 0,
            plain: Ring::new(most + tail),
            any: Ring::new(most + tail),
            blanks: Ring::new(most + tail),
            lines: 0,
            passed: 0,
            warnings: 0,
            open: None,
            warning: Warning::None,
            raised: false,
        };
        // A part ends before the line break of its last line, which one more byte shows.
        let length = part.end.saturating_sub(part.start).saturating_add(1);
        let mut input = input.take(length);
        // Whether a failure has begun whose text is still to come.
        let mut begun = false;
        let (mut at, mut raw) = (part.start, Vec::new());
        let read = if report { READ_REPORT } else { READ };
        while at < part.end {
            let Some((next, ended)) = read_line(&mut input, at, read, &mut raw)? else {
                break;
            };
            raw.truncate((part.end - at).min(raw.len() as u64) as usize);
            let end = if ended { next } else { next.min(part.end) };
            let raw = raw.strip_suffix(b"\n").unwrap_or(&raw);
            let line = Line {
                at: out.lines,
                range: at..end,
                start: None,
            };
            out.lines += 1;
            let from = std::mem::replace(&mut at, next);
            let text = parse::line_text(raw);
            if text.trim().is_empty() {
                out.blank(line);
                continue;
            }
            let Some(xml) = report.then(|| std::str::from_utf8(raw).ok()).flatten() else {
                out.take(&text, line, false);
                continue;
            };
            let said = Said::of(xml);
            for (span, first) in said.texts {
                let end = match span.end == xml.len() {
                    true => end,
                    false => from + span.end as u64,
                };
                let line = Line {
                    range: from + span.start as u64..end,
                    ..line
                };
                let text = parse::xml::unescape(&xml[span]);
                out.take(&text, line, first || std::mem::take(&mut begun));
            }
            begun |= said.begins;
            if FAILURE_END.is_match(xml) {
                (out.open, begun) = (None, false);
            }
        }
        Ok(out)
    }

    fn blank(&mut self, line: Line) {
        // The one below a warning goes with it.
        if std::mem::replace(&mut self.warning, Warning::None) == Warning::None {
            self.blanks.push(line);
        }
        self.open = None;
    }

    /// Take a line that says `t`. `first` says that a report's failure begins with it.
    fn take(&mut self, t: &str, mut line: Line, first: bool) {
        let below = match self.warning {
            Warning::None => false,
            Warning::Compiler => SOURCE.is_match(t),
            Warning::CMake => t.starts_with(char::is_whitespace),
        };
        if below && !first {
            return;
        }
        self.warning = Warning::None;
        if WARNING.is_match(t) && !first {
            self.warning = match t.starts_with("CMake") {
                true => Warning::CMake,
                false => Warning::Compiler,
            };
            self.warnings += 1;
            (self.open, self.raised) = (None, false);
            return;
        }
        for blank in self.blanks.lines.drain(..) {
            self.any.push(blank);
        }
        line.start = Start::of(t).or(first.then_some(Start::Other));
        self.any.push(line.clone());

        let passed = PASSED.is_match(t);
        self.passed += usize::from(passed);
        let echo = |c: regex::Captures<'_>| CARGO_ECHO.is_match(c["msg"].trim());
        let noise = passed
            || HGL_PROGRESS.is_match(t)
            || PROGRESS.is_match(t)
            || ERROR.captures(t).is_some_and(echo);
        if noise && !first {
            (self.open, self.raised) = (None, false);
            return;
        }
        self.plain.push(line.clone());
        if NOT_RUN.is_match(t) && !first {
            (self.open, self.raised) = (None, false);
            return;
        }
        if self.raised && CHAINED.is_match(t) {
            // The later traceback has the reason.
            self.found -= 1;
            self.blocks.truncate(self.found);
            (self.open, self.raised) = (None, false);
            return;
        }
        if let Some(open) = &mut self.open
            && !first
            && open.has(t, line.start)
            && (open.lines < BLOCK || open.start == Start::Case)
        {
            open.lines += 1;
            open.left |= line.start == Some(Start::Left);
            open.right |= line.start == Some(Start::Right);
            if open.lines <= BLOCK && self.found <= self.most {
                self.blocks[self.found - 1].push(line);
            }
            return;
        }
        self.raised = line.start == Some(Start::Python);
        self.open = line.start.map(Open::new);
        if self.open.is_some() {
            self.found += 1;
            if self.found <= self.most {
                self.blocks.push(vec![line]);
            }
        }
    }
}

/// What a line of a report says, without its tags.
struct Said {
    /// Each text, and whether a failure begins with it.
    texts: Vec<(Range<usize>, bool)>,
    /// A failure begins, and says nothing in this line.
    begins: bool,
}

impl Said {
    fn of(line: &str) -> Self {
        let text = |from: usize| {
            let from = from + BEFORE.find(&line[from..]).map_or(0, |m| m.end());
            let end = AFTER
                .find(&line[from..])
                .map_or(line.len(), |m| from + m.start());
            (!line[from..end].trim().is_empty()).then_some(from..end)
        };
        let Some(element) = ELEMENT.captures(line) else {
            let texts = text(0).into_iter().map(|t| (t, false)).collect();
            return Self {
                texts,
                begins: false,
            };
        };
        let tag = element.get(0).expect("the whole match").range();
        let closed = element.name("end").is_some();
        let empty = line[..tag.end].ends_with("/>");
        let attributes = if closed { tag.end } else { line.len() };
        let message = MESSAGE
            .captures(&line[tag.start..attributes])
            .and_then(|c| c.name("a").or(c.name("b")))
            .map(|m| tag.start + m.start()..tag.start + m.end())
            .filter(|m| !line[m.clone()].trim().is_empty());
        let body = (closed && !empty).then(|| text(tag.end)).flatten();
        // A body that has the reason itself needs no message above it.
        let alone = |body: &Range<usize>| {
            let said = parse::xml::unescape(&line[body.clone()]);
            Start::of(&said).is_some()
                || message.as_ref().is_none_or(|m| {
                    let message = parse::xml::unescape(&line[m.clone()]);
                    said.trim_start().starts_with(message.trim())
                })
        };
        let texts = match (&message, body) {
            (_, Some(body)) if alone(&body) => vec![(body, true)],
            (Some(message), body) => std::iter::once((message.clone(), true))
                .chain(body.map(|b| (b, false)))
                .collect(),
            // A check of Catch2 has its place in its attributes.
            _ if empty || element.name("whole").is_some() => vec![(tag, true)],
            _ => Vec::new(),
        };
        let begins = texts.is_empty();
        Self { texts, begins }
    }
}

/// Read the line at `at`: its first `most` bytes into `raw`. Where the next one starts, and
/// whether a line break is before it.
fn read_line(
    input: &mut impl BufRead,
    at: u64,
    most: u64,
    raw: &mut Vec<u8>,
) -> io::Result<Option<(u64, bool)>> {
    raw.clear();
    let mut read = input.by_ref().take(most).read_until(b'\n', raw)? as u64;
    let mut end = at + read;
    let mut ended = raw.ends_with(b"\n");
    let mut rest = Vec::new();
    while read == most && !ended {
        rest.clear();
        read = input.by_ref().take(most).read_until(b'\n', &mut rest)? as u64;
        ended = rest.ends_with(b"\n");
        end += read;
    }
    Ok((end > at).then_some((end, ended)))
}

/// A range to mask, and the most masked bytes to keep of each of its lines.
#[derive(Clone, Debug)]
pub(crate) struct Wanted {
    pub range: Range<u64>,
    pub line: usize,
}

/// Join lines that follow each other, up to what one log reply has. A longer line is alone,
/// and so is each side of a comparison that is too long to show: it is kept whole.
fn join<'a>(lines: impl IntoIterator<Item = &'a Line>, limits: &Failed) -> Vec<Wanted> {
    let lines: Vec<_> = lines.into_iter().collect();
    let width = limits.failed_line_bytes as usize;
    let long = |l: &Line| l.range.end - l.range.start > width as u64;
    let pair = |i: usize| {
        lines.get(i).zip(lines.get(i + 1)).is_some_and(|(l, r)| {
            (l.start, r.start) == (Some(Start::Left), Some(Start::Right))
                && r.at == l.at + 1
                && (long(l) || long(r))
        })
    };
    let mut out: Vec<Wanted> = Vec::new();
    for (i, Line { range, .. }) in lines.iter().enumerate() {
        if pair(i) || i > 0 && pair(i - 1) {
            out.push(Wanted {
                range: range.clone(),
                line: usize::MAX,
            });
            continue;
        }
        match out.last_mut() {
            Some(Wanted { range: r, line })
                if *line != usize::MAX && r.end == range.start && range.end - r.start <= MAX =>
            {
                r.end = range.end;
            }
            // Colours and entities take more bytes than they show.
            _ => out.push(Wanted {
                range: range.clone(),
                line: width * 4,
            }),
        }
    }
    out
}

/// How many lines each block shows.
fn share<'a>(
    blocks: impl Iterator<Item = &'a Vec<Line>> + Clone,
    mut lines: usize,
    bytes: &mut u64,
    limits: &Failed,
) -> Vec<usize> {
    let mut shown = vec![0; blocks.clone().count()];
    for most in [FIRST, BLOCK] {
        for (shown, block) in shown.iter_mut().zip(blocks.clone()) {
            while let Some(line) = block[..block.len().min(most)].get(*shown)
                && lines > 0
                && line.cost(limits) <= *bytes
            {
                *bytes -= line.cost(limits);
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
    pub reasons: Vec<Wanted>,
    /// The last lines, without those of `reasons`.
    pub last: Vec<Wanted>,
    blocks: usize,
    blocks_shown: usize,
    before: usize,
    lines: usize,
    passed: usize,
    warnings: usize,
}

/// `report` says that `text` is an XML report.
pub(crate) fn choose(text: &[u8], part: Range<u64>, report: bool, limits: &Failed) -> Choice {
    let from = (part.start as usize).min(text.len());
    let part = Part::read(&text[from..], part, report, limits).expect("a slice can be read");
    let (most, tail) = split(limits);
    let mut bytes = MAX;
    let shares = share(part.blocks.iter(), most, &mut bytes, limits);
    let blocks = part.blocks.iter().zip(&shares);
    let shown: Vec<_> = blocks.flat_map(|(block, n)| &block[..*n]).collect();
    let last = if part.found == 0 {
        part.any.last(most + tail, bytes, limits, |_| true)
    } else {
        part.plain.last(tail, bytes, limits, |line| {
            shown
                .binary_search_by_key(&line.range.start, |l| l.range.start)
                .is_err()
        })
    };
    Choice {
        blocks: part.found,
        blocks_shown: shares.iter().filter(|n| **n > 0).count(),
        before: last.first().map_or(part.lines, |l| l.at),
        lines: part.lines,
        passed: part.passed,
        warnings: part.warnings,
        reasons: join(shown, limits),
        last: join(&last, limits),
    }
}

/// The reasons of several parts of several files, in the lines that one test has for them.
pub(crate) struct Pool<'a> {
    limits: &'a Failed,
    blocks: Vec<(usize, Vec<Line>)>,
}

impl<'a> Pool<'a> {
    pub(crate) fn new(limits: &'a Failed) -> Self {
        Self {
            limits,
            blocks: Vec::new(),
        }
    }

    /// Whether no other block can be shown.
    pub(crate) fn full(&self) -> bool {
        self.blocks.len() >= split(self.limits).0
    }

    /// Read a part of the file with the number `file`. `input` is at its first byte.
    pub(crate) fn read(
        &mut self,
        file: usize,
        input: impl Read,
        part: Range<u64>,
        report: bool,
    ) -> io::Result<()> {
        if !self.full() {
            let part = Part::read(io::BufReader::new(input), part, report, self.limits)?;
            self.blocks
                .extend(part.blocks.into_iter().map(|b| (file, b)));
            self.blocks.truncate(split(self.limits).0);
        }
        Ok(())
    }

    /// What to show of each of `files` files.
    pub(crate) fn wanted(&self, files: usize) -> Vec<Vec<Wanted>> {
        let blocks = self.blocks.iter().map(|(_, block)| block);
        let shares = share(blocks, split(self.limits).0, &mut { MAX }, self.limits);
        let mut out = vec![Vec::new(); files];
        for ((file, block), n) in self.blocks.iter().zip(shares) {
            out[*file].extend(join(&block[..n], self.limits));
        }
        out
    }
}

/// The command that shows a part of a log, and what is left where one reply is too short.
pub(crate) fn command(run: &str, file: &str, part: Range<u64>) -> String {
    let next = part.start.saturating_add(MAX).min(part.end);
    let command = format!(
        "`hgl-ai test log {run} --step {file} --bytes {}-{next}`",
        part.start
    );
    if next == part.end {
        return command;
    }
    format!(
        "{command} (a reply has {MAX} bytes; the rest is {next}-{})",
        part.end
    )
}

impl Choice {
    /// Put the message together. `first` is the reason that the parser read, and `command`
    /// shows the whole output.
    pub(crate) fn message(
        &self,
        first: String,
        reasons: Vec<String>,
        last: Vec<String>,
        command: &str,
    ) -> String {
        let known = |l: &String| l.trim() == first.trim();
        // The panic of a test that ran `hgl test` can begin with a case that passed.
        let noise = self.lines > 0 && WARNING.is_match(&first)
            || self.blocks > 0 && PASSED.is_match(&first);
        let known = first.is_empty() || noise || reasons.iter().chain(&last).any(known);
        let mut message: Vec<_> = (!known).then_some(first).into_iter().collect();
        if self.blocks == 0 {
            message.extend(last);
            if self.lines > 0 {
                message.push(format!(
                    "[no reason found; lines before these {}; left out: warnings {}; output: {command}]",
                    self.before, self.warnings
                ));
            }
            return message.join("\n");
        }
        message.extend(reasons);
        if !last.is_empty() {
            message.push(LAST.into());
            message.extend(last);
        }
        message.push(format!(
            "[reasons {}, shown {}; left out: passed lines {}, warnings {}; output: {command}]",
            self.blocks, self.blocks_shown, self.passed, self.warnings
        ));
        message.join("\n")
    }
}

/// The closing line of a [`Choice::message`]: what is before its one figure that changes
/// when the message is shortened, that figure, and what is after it.
static CLOSING: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"^(\[reasons \d+, shown |\[no reason found; lines before these )(?:at most )?(\d+)(;.*\])$",
    )
});

/// Halve what a message shows between its first line and its closing one, which then tells
/// what is left. Reasons are kept from the start, other output from the end. None if there
/// is nothing between them.
pub(crate) fn shorten(message: &str) -> Option<String> {
    let lines: Vec<_> = message.split('\n').collect();
    let (first, rest) = lines.split_first()?;
    let closing = rest.last().and_then(|l| CLOSING.captures(l));
    let shown = &rest[..rest.len() - usize::from(closing.is_some())];
    if shown.is_empty() {
        return None;
    }
    let Some(closing) = closing else {
        let kept = &shown[shown.len().div_ceil(2)..];
        return Some([&[*first], kept].concat().join("\n"));
    };
    let figure: usize = closing[2].parse().ok()?;
    let (kept, figure) = if closing[1].starts_with("[reasons") {
        let kept = &shown[..shown.len() / 2];
        let kept = kept.strip_suffix(&[LAST]).unwrap_or(kept);
        let reasons = kept.iter().position(|l| *l == LAST).unwrap_or(kept.len());
        // The lines do not tell which of them begin a block. Each block has one, and the
        // first line of the message can be one.
        (kept, format!("at most {}", figure.min(reasons + 1)))
    } else {
        let gone = shown.len().div_ceil(2);
        (&shown[gone..], (figure + gone).to_string())
    };
    let closing = format!("{}{figure}{}", &closing[1], &closing[3]);
    Some([&[*first], kept, &[closing.as_str()]].concat().join("\n"))
}

/// A message without all but its first line. None if it has no other.
pub(crate) fn first_line(message: &str) -> Option<String> {
    message.split_once('\n').map(|(first, _)| first.to_owned())
}

/// Lay out the masked bytes of ranges: plain lines, each at most `width` bytes. `report`
/// says that they are from an XML report.
pub(crate) fn render(masked: &[Vec<u8>], report: bool, width: usize) -> Vec<String> {
    let line = |line: &str| match report {
        // An attribute has its line breaks as entities.
        true => plain(&parse::xml::unescape(line).replace(['\r', '\n'], " ")),
        false => plain(line),
    };
    let mut lines: Vec<String> = masked
        .iter()
        .flat_map(|part| {
            let part = String::from_utf8_lossy(part);
            part.lines().map(line).collect::<Vec<_>>()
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
