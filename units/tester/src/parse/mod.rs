//! Output parsers (BUILD-2): each turns a step's log into errors, warnings and test
//! results, with the byte range of each in the log. Parsers read the log as bytes, line by
//! line, so offsets are exact whatever the encoding; ANSI colours and a trailing `\r` are
//! ignored when matching.

mod cargo;
mod cc;
mod ctest;
mod hgltest;
mod junit;
mod lines;
mod msvc;
mod pytest;
pub(crate) mod xml;

pub(crate) use cargo::ECHO as CARGO_ECHO;
pub(crate) use hgltest::PROGRESS as HGL_PROGRESS;

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;

use crate::recipe::{ParserKind, Patterns};

/// Longest message kept for one error or test.
pub const MAX_MESSAGE: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
}

/// One error or warning as found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub severity: Severity,
    pub file: Option<String>,
    pub line: Option<u32>,
    pub col: Option<u32>,
    pub code: Option<String>,
    pub message: String,
    pub start: u64,
    pub end: u64,
    pub count: u64,
    /// The file the range is in, when not the log (an XML report).
    pub source: Option<String>,
}

impl Found {
    pub fn new(severity: Severity, message: impl Into<String>, start: u64, end: u64) -> Found {
        Found {
            severity,
            file: None,
            line: None,
            col: None,
            code: None,
            message: clip(message.into().trim()),
            start,
            end,
            count: 1,
            source: None,
        }
    }

    /// Kind for counting warnings: the code (a lint, a `-W` flag), else `warning`.
    pub fn kind(&self) -> String {
        self.code.clone().unwrap_or_else(|| "warning".into())
    }

    fn key(&self) -> (Option<&str>, Option<u32>, Option<u32>, Option<&str>, &str) {
        (
            self.file.as_deref(),
            self.line,
            self.col,
            self.code.as_deref(),
            &self.message,
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Pass,
    Fail,
    Skip,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestCase {
    /// Named XML cases only. Stable across report paths and inline byte offsets.
    pub xml_id: Option<[u8; 32]>,
    pub name: String,
    pub outcome: Outcome,
    pub message: String,
    pub start: u64,
    pub end: u64,
    pub source: Option<String>,
    /// The test binary or report it ran in, where the output names one: the same name in
    /// two binaries is two tests.
    pub group: Option<String>,
}

/// What one step's output said.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Parsed {
    /// XML input ended early or was structurally incomplete. Completed cases remain usable.
    pub incomplete_xml: bool,
    pub errors: Vec<Found>,
    pub warnings: Vec<Found>,
    pub tests: Vec<TestCase>,
    /// `hit`, `partial` or `miss`.
    pub cache: Option<&'static str>,
    /// Tests counted without names (passed, failed, skipped), from a tool's totals.
    pub unnamed: (u64, u64, u64),
    /// The standalone XML suites of the log that gave cases: each is a report.
    pub inline_suites: u64,
    /// One of the failures is no case: it stands for a step that named none.
    pub made_up_failure: bool,
}

impl Parsed {
    /// Whether a test that failed is known by its name.
    pub fn has_failed(&self) -> bool {
        self.tests.iter().any(|t| t.outcome == Outcome::Fail)
    }

    /// The cases that the output gave, or `None` if it gave none.
    pub(crate) fn counts(&self) -> Option<crate::build::Tests> {
        let of = |outcome| self.tests.iter().filter(|t| t.outcome == outcome).count() as u64;
        let failed = of(Outcome::Fail) + self.unnamed.1;
        let counts = crate::build::Tests {
            passed: of(Outcome::Pass) + self.unnamed.0,
            failed: failed - u64::from(self.made_up_failure),
            skipped: of(Outcome::Skip) + self.unnamed.2,
            failures: Vec::new(),
        };
        (counts.passed + counts.failed + counts.skipped > 0).then_some(counts)
    }

    fn push(&mut self, f: Found) {
        match f.severity {
            Severity::Error => self.errors.push(f),
            Severity::Warning => self.warnings.push(f),
        }
    }

    /// Fold identical errors and warnings (same file, line, column, code and message)
    /// into the first, counting them. Text logs can repeat the same result,
    /// so keep the last one per binary. Each XML testcase element is a
    /// separate observation, identified by its source and byte range.
    fn dedupe(&mut self, kind: ParserKind) {
        self.errors = dedupe(std::mem::take(&mut self.errors));
        self.warnings = dedupe(std::mem::take(&mut self.warnings));
        if matches!(kind, ParserKind::Junit | ParserKind::Catch2) {
            // Even unnamed XML cases are distinct observations.
            return;
        }
        type TestKey = (Option<String>, Option<String>, String);
        let mut at: HashMap<TestKey, usize> = HashMap::new();
        let mut tests: Vec<TestCase> = Vec::new();
        for t in std::mem::take(&mut self.tests) {
            let k = (t.group.clone(), t.source.clone(), t.name.clone());
            match at.get(&k) {
                Some(&i) => tests[i] = t,
                None => {
                    at.insert(k, tests.len());
                    tests.push(t);
                }
            }
        }
        self.tests = tests;
    }
}

/// What makes two findings the same: file, line, column, code and message.
pub type DiagKey = (
    Option<String>,
    Option<u32>,
    Option<u32>,
    Option<String>,
    String,
);

pub fn dedupe(items: Vec<Found>) -> Vec<Found> {
    let mut out: Vec<Found> = Vec::with_capacity(items.len());
    let mut at: HashMap<DiagKey, usize> = HashMap::new();
    for f in items {
        let (file, line, col, code, msg) = f.key();
        let k = (
            file.map(String::from),
            line,
            col,
            code.map(String::from),
            msg.to_string(),
        );
        match at.get(&k) {
            Some(&i) => out[i].count += f.count,
            None => {
                at.insert(k, out.len());
                out.push(f);
            }
        }
    }
    out
}

/// Inputs beside the log: XML reports kept as artifacts (path shown, bytes).
pub struct Reports<'a> {
    pub files: Vec<(String, &'a [u8])>,
}

/// Parse the log and any XML reports together. A saved report cannot
/// supersede an inline failure or establish that a repeated case is unique.
pub fn parse(
    kind: ParserKind,
    log: &[u8],
    patterns: Option<&Patterns>,
    reports: &Reports<'_>,
) -> Parsed {
    let mut p = match kind {
        ParserKind::Cargo => cargo::parse(log),
        ParserKind::Gcc | ParserKind::Clang => cc::parse(log),
        ParserKind::Msvc => msvc::parse(log),
        ParserKind::Ctest => ctest::parse(log),
        ParserKind::Junit | ParserKind::Catch2 => {
            let mut all = junit::parse(log, None);
            for (name, bytes) in reports.files.iter().filter(|(n, _)| n.ends_with(".xml")) {
                let p = junit::parse(bytes, Some(name));
                all.incomplete_xml |= p.incomplete_xml;
                all.errors.extend(p.errors);
                all.tests.extend(p.tests);
            }
            all
        }
        ParserKind::HglTest => hgltest::parse(log),
        ParserKind::Lines => lines::parse(log, patterns),
    };
    p.dedupe(kind);
    p
}

pub(crate) fn shift_offsets(p: &mut Parsed, offset: u64) {
    if offset == 0 {
        return;
    }
    for t in &mut p.tests {
        if t.source.is_none() {
            t.start += offset;
            t.end += offset;
        }
    }
    for f in p.errors.iter_mut().chain(&mut p.warnings) {
        if f.source.is_none() {
            f.start += offset;
            f.end += offset;
        }
    }
}

/// The tests of a log in which one failed, by whichever test tool wrote it: for a step whose
/// own parser found none (hgl-ai#4205). `times` the step ran, one log after the other, and
/// each one's result of a test counts.
pub fn failed_tests(log: &[u8], times: u32) -> Option<Parsed> {
    let tools = [cargo::parse, ctest::parse, pytest::parse, hgltest::parse];
    tools.iter().find_map(|parse| {
        let mut p = parse(log);
        if times <= 1 {
            p.dedupe(ParserKind::Lines);
        }
        p.has_failed().then_some(p)
    })
}

/// Like [`failed_tests`], over disjoint `(offset, bytes)` slices of one log so open
/// failure sections end at each slice boundary and never span supervisor diagnostics
/// between repetitions.
pub(crate) fn failed_tests_in_slices(slices: &[(u64, &[u8])], times: u32) -> Option<Parsed> {
    if let [(offset, slice)] = slices {
        let mut p = failed_tests(slice, times)?;
        shift_offsets(&mut p, *offset);
        return Some(p);
    }
    let tools = [cargo::parse, ctest::parse, pytest::parse, hgltest::parse];
    tools.iter().find_map(|parse| {
        let mut combined = Parsed::default();
        for &(offset, slice) in slices {
            let mut p = parse(slice);
            shift_offsets(&mut p, offset);
            combined.tests.extend(p.tests);
            combined.errors.extend(p.errors);
            combined.warnings.extend(p.warnings);
            combined.unnamed.0 += p.unnamed.0;
            combined.unnamed.1 += p.unnamed.1;
            combined.unnamed.2 += p.unnamed.2;
            if p.cache.is_some() {
                combined.cache = p.cache;
            }
        }
        if times <= 1 {
            combined.dedupe(ParserKind::Lines);
        }
        combined.has_failed().then_some(combined)
    })
}

/// One line of a log: its byte range (without the newline) and its text for matching
/// (lossy UTF-8, ANSI escapes and a trailing `\r` removed).
#[derive(Debug, Clone)]
pub struct Line<'a> {
    pub start: u64,
    pub end: u64,
    pub text: Cow<'a, str>,
}

pub fn lines(log: &[u8]) -> Vec<Line<'_>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    for raw in log.split(|b| *b == b'\n') {
        let start = pos;
        pos += raw.len() + 1;
        if start >= log.len() && raw.is_empty() {
            break;
        }
        out.push(Line {
            start: start as u64,
            end: (start + raw.len()) as u64,
            text: line_text(raw),
        });
    }
    out
}

/// A line's text for matching ([`Line::text`]), from its bytes without the newline.
pub(crate) fn line_text(raw: &[u8]) -> Cow<'_, str> {
    let mut t = String::from_utf8_lossy(raw);
    if t.ends_with('\r') {
        t.to_mut().pop();
    }
    if t.contains('\x1b') {
        t = Cow::Owned(strip_ansi(&t));
    }
    t
}

static ANSI: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07]*\x07").unwrap());

pub fn strip_ansi(s: &str) -> String {
    ANSI.replace_all(s, "").into_owned()
}

/// Cut a message to [`MAX_MESSAGE`] bytes on a character boundary.
pub fn clip(s: &str) -> String {
    if s.len() <= MAX_MESSAGE {
        return s.to_string();
    }
    let mut end = MAX_MESSAGE;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// `CMake Error at CMakeLists.txt:12 (find_package):` and the indented lines after it,
/// shared by the C and C++ parsers. Returns the finding and the lines it used.
fn cmake(all: &[Line<'_>], i: usize) -> Option<(Found, usize)> {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^CMake (?P<sev>Error|Warning)(?: \(dev\))?(?: at (?P<file>[^:]+):(?P<line>\d+)(?: \((?P<cmd>[^)]*)\))?)?:\s*(?P<msg>.*)$").unwrap()
    });
    let c = RE.captures(&all[i].text)?;
    let mut msg = c["msg"].trim().to_string();
    let mut j = i + 1;
    let mut end = all[i].end;
    while j < all.len() && (all[j].text.starts_with("  ") || all[j].text.is_empty()) {
        if all[j].text.is_empty() && (j + 1 >= all.len() || !all[j + 1].text.starts_with("  ")) {
            break;
        }
        let t = all[j].text.trim();
        if !t.is_empty() {
            if !msg.is_empty() {
                msg.push(' ');
            }
            msg.push_str(t);
        }
        end = all[j].end;
        j += 1;
    }
    let sev = if &c["sev"] == "Error" {
        Severity::Error
    } else {
        Severity::Warning
    };
    let mut f = Found::new(sev, msg, all[i].start, end);
    f.file = c.name("file").map(|m| m.as_str().to_string());
    f.line = c.name("line").and_then(|m| m.as_str().parse().ok());
    f.code = Some(if sev == Severity::Error {
        "cmake".into()
    } else {
        "cmake-warning".into()
    });
    Some((f, j - i))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_offsets_are_exact() {
        let log = b"a\r\n\xffb\n\x1b[31mred\x1b[0m\nlast";
        let ls = lines(log);
        assert_eq!(ls.len(), 4);
        assert_eq!((ls[0].start, ls[0].end, ls[0].text.as_ref()), (0, 2, "a"));
        assert_eq!((ls[1].start, ls[1].end), (3, 5));
        assert_eq!(ls[2].text, "red");
        assert_eq!(&log[ls[3].start as usize..ls[3].end as usize], b"last");
        assert_eq!(lines(b"x\n").len(), 1);
        assert!(lines(b"").is_empty());
    }

    #[test]
    fn dedupe_counts() {
        let a = Found::new(Severity::Error, "boom", 0, 4);
        let mut b = a.clone();
        b.start = 10;
        let mut c = a.clone();
        c.line = Some(3);
        let d = dedupe(vec![a, b, c]);
        assert_eq!(d.len(), 2);
        assert_eq!((d[0].count, d[0].start), (2, 0));
    }

    #[test]
    fn clips_on_a_boundary() {
        let s = "é".repeat(MAX_MESSAGE);
        let c = clip(&s);
        assert!(c.len() <= MAX_MESSAGE + 3 && c.ends_with('…'));
    }

    #[test]
    fn failed_tests_keeps_warnings_and_errors() {
        let log = b"warning: check this\ntest a ... FAILED\n";
        let parsed = failed_tests(log, 1).unwrap();
        assert_eq!(parsed.tests.len(), 1);
        assert_eq!(parsed.tests[0].name, "a");
        assert_eq!(parsed.warnings.len(), 1);
        assert_eq!(parsed.warnings[0].message, "check this");
        assert_eq!(failed_tests_in_slices(&[(0, log)], 1), Some(parsed));
    }
}
