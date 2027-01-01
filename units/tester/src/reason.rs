//! Which lines of a failed test's output say why it failed (hgl-ai#7234). It chooses byte
//! ranges in one pass that keeps no more lines than can be shown. [`show`] masks those ranges
//! in their log and lays out what is left.
use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, Read};
use std::ops::Range;
use std::sync::LazyLock;

use hgl_ai_kit::failure_log::CheckoutPaths;
use regex::Regex;

use crate::config::Failed;
use crate::log::Span;
use crate::parse::{self, CARGO_ECHO, HGL_PROGRESS};
use crate::redact::cut;
use crate::report_text::{self, Said, Scanner};

/// The most lines of one block, its first included.
const BLOCK: usize = 8;
/// What each block gives before any gives more.
const FIRST: usize = 2;
/// The most that one test shows, and one range of a log reply.
const MAX: u64 = crate::log::MAX;
/// What is read of a line to tell what it is. Of a report all counts, as markup can end there.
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
        r"^passed\s+(?:rejection|executable)\s|^test .+ \.\.\. ok(?: <\d+\.\d+s>)?$|^\s*\d+/\d+ Test +#\d+: .* Passed |^\S+::\S+ PASSED\b",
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
    /// Whether it has the entities of XML.
    xml: bool,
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
        let mut scanner = Scanner::default();
        // The start tag of a failure, until it is known whether to show it.
        let mut tag: Vec<Line> = Vec::new();
        let (mut at, mut raw) = (part.start, Vec::new());
        let read = if report { READ_REPORT } else { READ };
        while at < part.end {
            let Some((next, ended)) = read_line(&mut input, at, read, &mut raw)? else {
                break;
            };
            // Also a line whose end was found can be longer than what is kept of it.
            let whole = next - at == raw.len() as u64;
            raw.truncate((part.end - at).min(raw.len() as u64) as usize);
            let end = if ended { next } else { next.min(part.end) };
            let length = raw.len() - usize::from(raw.ends_with(b"\n"));
            let raw = &mut raw[..length];
            let line = Line {
                at: out.lines,
                range: at..end,
                xml: false,
                start: None,
            };
            out.lines += 1;
            let from = std::mem::replace(&mut at, next);
            let text = parse::line_text(raw);
            if text.trim().is_empty() && (whole || !report) {
                out.blank(line);
                continue;
            }
            if !report {
                out.take(&text, line, false);
                continue;
            }
            let text = crate::log::utf8(raw);
            let of = |span: Range<usize>, xml| Line {
                range: from + span.start as u64..match span.end == text.len() {
                    true => end,
                    false => from + span.end as u64,
                },
                xml,
                ..line
            };
            let reason = |t: &str| Start::of(t).is_some();
            scanner.line(text, reason, |said| match said {
                Said::Text { span, xml, first } => {
                    let t = report_text::head(&text[span.clone()], xml);
                    out.take(&t, of(span, xml), first);
                }
                Said::Piece(span) if tag.len() < BLOCK => tag.push(of(span, true)),
                Said::Piece(_) => {}
                Said::Tag(shown) => {
                    for (n, piece) in tag.drain(..).enumerate().filter(|_| shown) {
                        out.take("", piece, n == 0);
                    }
                }
                Said::End => out.open = None,
            });
            if !whole {
                scanner.lost();
                tag.clear();
                out.open = None;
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

/// What to show of a log, by its ranges there.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Wanted {
    Lines {
        range: Range<u64>,
        xml: bool,
    },
    /// The sides of a comparison that is too long to show, and whether each is XML.
    Pair([(Range<u64>, bool); 2]),
}

/// Join lines that follow each other, up to what one log reply has. A longer line is alone.
fn join<'a>(lines: impl IntoIterator<Item = &'a Line>, limits: &Failed) -> Vec<Wanted> {
    let long = |l: &Line| l.range.end - l.range.start > limits.failed_line_bytes.into();
    let mut lines = lines.into_iter().peekable();
    let mut out: Vec<Wanted> = Vec::new();
    while let Some(line) = lines.next() {
        let right = lines.next_if(|r| {
            (line.start, r.start) == (Some(Start::Left), Some(Start::Right))
                && r.at == line.at + 1
                && (long(line) || long(r))
        });
        if let Some(right) = right {
            out.push(Wanted::Pair(
                [line, right].map(|l| (l.range.clone(), l.xml)),
            ));
            continue;
        }
        let next = &line.range;
        match out.last_mut() {
            Some(Wanted::Lines { range, xml })
                if *xml == line.xml && range.end == next.start && next.end - range.start <= MAX =>
            {
                range.end = next.end;
            }
            _ => out.push(Wanted::Lines {
                range: next.clone(),
                xml: line.xml,
            }),
        }
    }
    out
}

/// The masked lines of each of `wanted`, none longer than `width` bytes. What is the same is
/// read once, and of the long comparisons only one is held at a time.
pub(crate) fn show(
    input: impl Read,
    wanted: &[Wanted],
    checkout: Option<&CheckoutPaths<'_>>,
    width: usize,
) -> io::Result<Vec<Vec<String>>> {
    let mut known = HashMap::new();
    let places: Vec<usize> = wanted
        .iter()
        .map(|w| {
            let next = known.len();
            *known.entry(w).or_insert(next)
        })
        .collect();
    let mut parts = Vec::new();
    for (wanted, &place) in &known {
        match wanted {
            // Colours and entities take more bytes than they show.
            Wanted::Lines { range, xml } => parts.push((range.clone(), width * 4, place, *xml)),
            Wanted::Pair(sides) => {
                for (range, xml) in sides {
                    parts.push((range.clone(), usize::MAX, place, *xml));
                }
            }
        }
    }
    parts.sort_by_key(|(range, _, place, _)| (range.start, range.end, *place));
    let spans: Vec<_> = parts
        .iter()
        .map(|(range, most, _, xml)| Span {
            range: range.clone(),
            most: *most,
            xml: *xml,
        })
        .collect();
    let mut shown = vec![Vec::new(); known.len()];
    let mut lefts: HashMap<usize, String> = HashMap::new();
    crate::log::redacted_lines(input, &spans, checkout, |n, masked| {
        let (_, most, place, xml) = parts[n];
        let masked = String::from_utf8_lossy(&masked);
        if most != usize::MAX {
            let lines = masked.lines().map(|l| short(laid_out(l, xml), width));
            shown[place].extend(lines);
            return;
        }
        let side = laid_out(&masked, xml);
        let Some(left) = lefts.remove(&place) else {
            lefts.insert(place, side);
            return;
        };
        let (left, right) = difference(&left, &side, width).unwrap_or((left, side));
        shown[place].extend([left, right].map(|l| short(l, width)));
    })?;
    Ok(places.into_iter().map(|p| shown[p].clone()).collect())
}

/// The start of a line, without the memory of its rest.
fn short(line: String, width: usize) -> String {
    let mut line = cut(line, width);
    line.shrink_to_fit();
    line
}

fn laid_out(line: &str, xml: bool) -> String {
    match xml {
        // An attribute has its line breaks as entities.
        true => plain(&parse::xml::unescape(line).replace(['\r', '\n'], " ")),
        false => plain(line),
    }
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
    reasons: Vec<Vec<Wanted>>,
    /// The last lines, without those of `reasons`.
    last: Vec<Wanted>,
    blocks: usize,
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
    let shown: Vec<_> = blocks.clone().flat_map(|(block, n)| &block[..*n]).collect();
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
        before: last.first().map_or(part.lines, |l| l.at),
        lines: part.lines,
        passed: part.passed,
        warnings: part.warnings,
        reasons: blocks
            .filter(|(_, n)| **n > 0)
            .map(|(block, n)| join(&block[..*n], limits))
            .collect(),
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
    /// Keep each block's ranges together until we know how many masked lines they gave.
    pub(crate) fn wanted(&self) -> impl Iterator<Item = &Wanted> {
        self.reasons.iter().flatten().chain(&self.last)
    }

    /// Consume this choice's part of the output of [`show`], in [`Self::wanted`] order.
    pub(crate) fn message(
        &self,
        first: String,
        shown: &mut impl Iterator<Item = Vec<String>>,
        command: &str,
    ) -> String {
        let mut message = Vec::new();
        let mut lengths = Vec::new();
        for block in &self.reasons {
            let before = message.len();
            message.extend(shown.by_ref().take(block.len()).flatten());
            if message.len() > before {
                lengths.push(message.len() - before);
            }
        }
        let last: Vec<_> = shown.take(self.last.len()).flatten().collect();
        // The panic of a test that ran `hgl test` can begin with a case that passed.
        let noise = self.lines > 0 && WARNING.is_match(&first)
            || self.blocks > 0 && PASSED.is_match(&first);
        let known = message
            .iter()
            .chain(&last)
            .any(|l| l.trim() == first.trim());
        let parser = usize::from(!first.is_empty() && !noise && !known);
        if parser == 1 {
            message.insert(0, first);
        }
        if self.blocks == 0 {
            message.extend(last);
            if self.lines > 0 {
                message.push(format!(
                    "[no reason found; lines before these {}; parser {parser}; left out: warnings {}; output: {command}]",
                    self.before, self.warnings
                ));
            }
            return fit(message.join("\n"));
        }
        if !last.is_empty() {
            message.push(LAST.into());
            message.extend(last);
        }
        message.push(format!(
            "[reasons {}, {}; left out: passed lines {}, warnings {}; output: {command}]",
            self.blocks,
            layout(parser, &lengths),
            self.passed,
            self.warnings
        ));
        fit(message.join("\n"))
    }
}

fn layout(parser: usize, lengths: &[usize]) -> String {
    let sizes = if lengths.is_empty() {
        "-".to_owned()
    } else {
        lengths
            .iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join(",")
    };
    format!(
        "shown {}; parser {parser}; block lines {sizes}",
        lengths.len()
    )
}

static REASONS: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"^(\[reasons \d+, )shown \d+; parser ([01]); block lines (-|\d+(?:,\d+)*)(;.*\])$")
});
static NO_REASON: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^(\[no reason found; lines before these )(\d+)(;.*\])$"));

/// Selection estimates the cost of log lines. Masking, the parser lead and the
/// footer change it. Only on overflow, find the most lines that fit with their
/// updated footer. The bounded first line and log command fit on their own.
pub(crate) fn fit(message: String) -> String {
    if message.len() <= MAX as usize {
        return message;
    }
    let lines: Vec<_> = message.split('\n').collect();
    let mut low = 0;
    let mut high = lines.len().saturating_sub(2);
    let mut best = None;
    while low < high {
        let mid = low.midpoint(high);
        let Some(candidate) = reduce(&lines, |_| mid) else {
            break;
        };
        if candidate.len() <= MAX as usize {
            best = Some(candidate);
            low = mid + 1;
        } else {
            high = mid;
        }
    }
    best.unwrap_or_else(|| cut(message, MAX as usize))
}

/// Keep the first line and footer. Halve the rest from the end for reasons, from the
/// start for other output. A partial block still counts, with only its remaining lines.
pub(crate) fn shorten(message: &str) -> Option<String> {
    let lines: Vec<_> = message.split('\n').collect();
    reduce(&lines, |n| n / 2)
}

/// `keep` chooses how many of the lines between the first and the footer survive.
fn reduce(lines: &[&str], keep: impl FnOnce(usize) -> usize) -> Option<String> {
    let (first, rest) = lines.split_first()?;
    let (footer, shown) = rest.split_last()?;
    if let Some(c) = REASONS.captures(footer) {
        if shown.is_empty() {
            return None;
        }
        let parser = c[2].parse::<usize>().ok()?;
        let mut kept = &lines[..1 + keep(shown.len())];
        let mut room = kept.len() - parser;
        let mut lengths = Vec::new();
        for size in c[3].split(',').take_while(|s| *s != "-") {
            if room == 0 {
                break;
            }
            let n = room.min(size.parse().ok()?);
            lengths.push(n);
            room -= n;
        }
        // Only the line immediately after the blocks is a separator.
        if room == 1 && kept.last() == Some(&LAST) && kept.len() > 1 {
            kept = &kept[..kept.len() - 1];
        }
        let closing = format!("{}{}{}", &c[1], layout(parser, &lengths), &c[4]);
        return Some([kept, &[closing.as_str()]].concat().join("\n"));
    }
    if let Some(c) = NO_REASON.captures(footer) {
        if shown.is_empty() {
            return None;
        }
        let gone = shown.len() - keep(shown.len());
        let before = c[2].parse::<usize>().ok()?.checked_add(gone)?;
        let closing = format!("{}{before}{}", &c[1], &c[3]);
        return Some(
            [&[*first], &shown[gone..], &[closing.as_str()]]
                .concat()
                .join("\n"),
        );
    }
    let kept = &rest[rest.len() - keep(rest.len())..];
    Some([&[*first], kept].concat().join("\n"))
}

/// A message without all but its first line. None if it has no other.
pub(crate) fn first_line(message: &str) -> Option<String> {
    message.split_once('\n').map(|(first, _)| first.to_owned())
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
