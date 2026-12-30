//! `junit`, `catch2`: JUnit XML (`<testcase>` with `<failure>`, `<error>` or `<skipped>`),
//! as CTest's `--output-junit`, Catch2's `--reporter junit` and GoogleTest's
//! `--gtest_output=xml` write it. A small reader of its own: elements, attributes, text,
//! CDATA, comments, processing instructions and built-in entity references.
//! DTDs and other unsupported declarations invalidate the evidence.

use sha2::{Digest, Sha256};
use std::collections::HashMap;

use super::xml::unescape;
use super::{Found, Outcome, Parsed, Severity, TestCase, clip};

/// Keep normalized XML names separate. Display names can collapse distinct
/// classes, and a retry may write a different file or use stdout.
/// Extend a fixed-size suite key so each case takes constant space even
/// with deeply nested suites or long ancestor names.
fn identity(parent: Option<&[u8; 32]>, names: &[&str]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(parent.unwrap_or(&[0; 32]));
    for name in names {
        hash.update((name.len() as u64).to_be_bytes());
        hash.update(name.as_bytes());
    }
    hash.finalize().into()
}

impl Parsed {
    pub(crate) fn xml_failures_covered_by(&self, retry: &Self) -> bool {
        if self.incomplete_xml || retry.incomplete_xml {
            return false;
        }
        // XML supplies no independent occurrence ID. A path can be reused
        // for a copy of another report, so a repeated identity in either
        // attempt cannot establish which occurrence passed.
        fn index(p: &Parsed) -> HashMap<&[u8; 32], Option<Outcome>> {
            let mut cases = HashMap::new();
            for t in &p.tests {
                let Some(id) = &t.xml_id else { continue };
                cases
                    .entry(id)
                    .and_modify(|entry| *entry = None)
                    .or_insert(Some(t.outcome));
            }
            cases
        }
        let first = index(self);
        let fresh = index(retry);
        self.tests
            .iter()
            .filter(|t| t.outcome == Outcome::Fail)
            .all(|t| {
                let Some(id) = &t.xml_id else { return false };
                first.get(id) == Some(&Some(Outcome::Fail))
                    && fresh.get(id) == Some(&Some(Outcome::Pass))
            })
    }
}

pub fn parse(xml: &[u8], source: Option<&str>) -> Parsed {
    let mut p = Parsed::default();
    let mut r = Reader {
        b: xml,
        pos: if xml.starts_with(b"\xef\xbb\xbf") {
            3
        } else {
            0
        },
        ..Reader::default()
    };
    if source.is_none() && !r.seek_report(&mut p.incomplete_xml) {
        return p;
    }
    let mut elements = Vec::new();
    let mut suite = false;
    let mut suite_id = None;
    let mut counted = 0;
    let mut parents = Vec::new();
    let mut case: Option<Case> = None;
    while let Some(tok) = r.next(None) {
        p.incomplete_xml |= matches!(
            &tok,
            Tok::Open {
                malformed: true,
                ..
            }
        );
        // An artifact must be a single document. Only the log can carry
        // unrelated text or multiple independent suite roots.
        if source.is_some() && elements.is_empty() {
            match &tok {
                Tok::Open { name, .. } if matches!(name.as_str(), "testsuite" | "testsuites") => {
                    p.incomplete_xml |= suite;
                }
                Tok::Text(text) if text.trim().is_empty() => {}
                _ => {
                    p.incomplete_xml = true;
                    break;
                }
            }
        }
        // Consume a result as one subtree. Its explicit close bounds even
        // malformed diagnostics, and only their text contributes to the result.
        if let Tok::Open {
            name, attrs, empty, ..
        } = &tok
            && matches!(name.as_str(), "failure" | "error" | "skipped")
            && let Some(c) = case.as_mut()
        {
            let mut text = String::new();
            if !empty && !r.consume_element(name, &mut p.incomplete_xml, Some(&mut text)) {
                break;
            }
            let outcome = if name == "skipped" {
                Outcome::Skip
            } else {
                Outcome::Fail
            };
            let msg = attr(attrs, "message").unwrap_or_default();
            let kind = attr(attrs, "type").unwrap_or_default();
            apply(c, outcome, &msg, &kind, &text);
            continue;
        }
        let diagnostic = match &tok {
            Tok::BrokenOpen(_) => true,
            Tok::Open { name, .. } => {
                !matches!(name.as_str(), "testsuite" | "testsuites" | "testcase")
            }
            _ => false,
        };
        if diagnostic {
            if !r.skip_diagnostic(tok, &mut p.incomplete_xml) {
                break;
            }
            continue;
        }
        // Check nesting independently of case extraction so a broken tail
        // cannot hide a failure from a completed case.
        match &tok {
            Tok::Open { name, empty, .. } => {
                // Only suites can enclose a suite or case. Keep diagnostic
                // examples out of both the failure list and retry evidence.
                if matches!(name.as_str(), "testsuite" | "testsuites" | "testcase")
                    && elements.len() != parents.len()
                {
                    p.incomplete_xml = true;
                    if !empty && !r.consume_element(name, &mut p.incomplete_xml, None) {
                        break;
                    }
                    continue;
                }
                suite |= matches!(name.as_str(), "testsuite" | "testsuites");
                if !empty {
                    elements.push(name.clone());
                }
            }
            Tok::Close { name, .. } => {
                // An unrelated end tag cannot end a diagnostic and expose
                // its examples as direct children of a suite.
                if elements.last() != Some(name) {
                    p.incomplete_xml = true;
                    continue;
                }
                elements.pop();
            }
            Tok::Malformed | Tok::BrokenOpen(_) => p.incomplete_xml = true,
            Tok::Text(_) => {}
        }
        match tok {
            Tok::Malformed | Tok::BrokenOpen(_) => continue,
            Tok::Open {
                name,
                attrs,
                start,
                empty,
                ..
            } => match name.as_str() {
                "testsuite" | "testsuites" if !empty => {
                    let suite_name = attr(&attrs, "name").unwrap_or_default();
                    // An anonymous aggregate changes the XML nesting but
                    // provides no evidence of a different test identity.
                    parents.push(suite_id);
                    if name != "testsuites" || !suite_name.trim().is_empty() {
                        suite_id = Some(identity(suite_id.as_ref(), &[&name, &suite_name]));
                    }
                }
                "testcase" => {
                    let n = attr(&attrs, "name").unwrap_or_default();
                    let class = attr(&attrs, "classname").unwrap_or_default();
                    let id =
                        (!n.trim().is_empty()).then(|| identity(suite_id.as_ref(), &[&class, &n]));
                    let n = if id.is_none() {
                        "(unnamed)".to_string()
                    } else {
                        n
                    };
                    let full = if class.is_empty() || class.ends_with(".global") || class == n {
                        n
                    } else {
                        format!("{class}.{n}")
                    };
                    let skipped = matches!(
                        attr(&attrs, "status").as_deref(),
                        Some("notrun" | "skipped" | "disabled")
                    );
                    let c = Case {
                        id,
                        name: full,
                        outcome: if skipped {
                            Outcome::Skip
                        } else {
                            Outcome::Pass
                        },
                        message: String::new(),
                        start,
                        end: r.pos as u64,
                    };
                    if empty {
                        c.record(&mut p, source);
                    } else {
                        case = Some(c);
                    }
                }
                _ => {}
            },
            Tok::Text(_) => {}
            Tok::Close { name, end } => match name.as_str() {
                "testsuite" | "testsuites" => {
                    suite_id = parents.pop().flatten();
                }
                "testcase" => {
                    if let Some(mut c) = case.take() {
                        c.end = end;
                        c.record(&mut p, source);
                    }
                }
                _ => {}
            },
        }
        if source.is_none() && suite && elements.is_empty() {
            // A standalone suite of the log is a report of its own, if it gave cases.
            p.inline_suites += u64::from(p.tests.len() > counted);
            counted = p.tests.len();
            if !r.seek_report(&mut p.incomplete_xml) {
                break;
            }
            suite = false;
        }
    }
    // An unterminated token with no recovery boundary stops the reader.
    p.incomplete_xml |= r.pos != xml.len() || !elements.is_empty() || case.is_some();
    p.incomplete_xml |= !suite;
    if !suite && source.is_some() {
        let mut f = Found::new(Severity::Error, "the report is not JUnit XML", 0, 0);
        f.source = source.map(String::from);
        p.errors.push(f);
    }
    p
}

struct Case {
    id: Option<[u8; 32]>,
    name: String,
    outcome: Outcome,
    message: String,
    start: u64,
    end: u64,
}

impl Case {
    fn record(self, parsed: &mut Parsed, source: Option<&str>) {
        // After losing framing, keep looking for diagnostics without
        // counting a possible example as a passing or skipped test.
        if parsed.incomplete_xml && self.outcome != Outcome::Fail {
            return;
        }
        parsed.tests.push(TestCase {
            xml_id: self.id,
            name: self.name,
            outcome: self.outcome,
            message: clip(self.message.trim()),
            start: self.start,
            end: self.end,
            source: source.map(String::from),
            group: None,
        });
    }
}

/// Record a `<failure>`/`<error>`/`<skipped>`: its message attribute, else the first
/// lines of its text, and a Catch2 `at file:line` when the text has one.
fn apply(c: &mut Case, outcome: Outcome, msg: &str, kind: &str, text: &str) {
    if c.outcome == Outcome::Fail {
        return; // the first failure is the one to show
    }
    c.outcome = outcome;
    let text = text.trim();
    let mut m = if !msg.trim().is_empty() {
        msg.trim().to_string()
    } else {
        text.lines().take(3).collect::<Vec<_>>().join("\n")
    };
    if m.is_empty() {
        m = kind.to_string();
    }
    if let Some(at) = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| l.starts_with("at ") && l.contains(':'))
        && !m.contains(at)
    {
        m.push('\n');
        m.push_str(at);
    }
    c.message = m;
}

fn attr(attrs: &[(String, String)], k: &str) -> Option<String> {
    attrs.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone())
}

fn find(h: &[u8], n: &[u8]) -> Option<usize> {
    h.windows(n.len()).position(|w| w == n)
}

enum Tok {
    Malformed,
    BrokenOpen(String),
    Open {
        name: String,
        attrs: Vec<(String, String)>,
        start: u64,
        empty: bool,
        malformed: bool,
    },
    Close {
        name: String,
        end: u64,
    },
    Text(String),
}

/// Already open when a malformed child attribute reaches the next tag.
#[derive(Clone, Copy)]
struct Diagnostic<'a> {
    root: &'a [u8],
    nearest: &'a HashMap<String, usize>,
}

impl Diagnostic<'_> {
    fn contains(self, name: &str) -> bool {
        matches_boundary(self.root, name) || self.nearest.contains_key(name)
    }
}

#[derive(Default)]
struct Reader<'a> {
    b: &'a [u8],
    pos: usize,
    ends: Ends,
    // Speculative fragments use literal XML delimiters only, so recovery
    // cannot recursively start another lookahead.
    literal_only: bool,
    // Offset since which a line break would end a diagnostic prefix.
    log_prefix: Option<usize>,
}

/// Cache the next terminator (or EOF) for each kind. Recovery from
/// repeated broken openers must not keep searching the same suffix.
#[derive(Default)]
struct Ends {
    comment: usize,
    instruction: usize,
    cdata: usize,
    single_quote: usize,
    double_quote: usize,
    backtick: usize,
    xml_single_quote: usize,
    xml_double_quote: usize,
    line: usize,
}

enum Metadata<'a> {
    Declaration,
    Opaque,
    Cdata(&'a [u8]),
    Invalid,
    Unsupported,
}

impl<'a> Reader<'a> {
    /// Consuming XML (including a whole suite) only ends a log prefix if
    /// it crosses a line boundary. Check each intervening byte at most once.
    fn has_log_prefix(&mut self) -> bool {
        let Some(from) = self.log_prefix else {
            return false;
        };
        let same_line = !self.b[from..self.pos]
            .iter()
            .any(|b| matches!(b, b'\r' | b'\n'));
        self.log_prefix = same_line.then_some(self.pos);
        same_line
    }

    /// Scan mixed output from left to right. Consume quoted diagnostics
    /// and XML metadata as whole spans before recognizing a suite root.
    fn seek_report(&mut self, incomplete: &mut bool) -> bool {
        let mut declaration = false;
        while let Some(&byte) = self.b.get(self.pos) {
            let rest = &self.b[self.pos..];
            match byte {
                b'\r' | b'\n' => self.log_prefix = None,
                b'"' | b'\'' | b'`' if !self.apostrophe() => {
                    *incomplete |= !self.skip_log_quote(byte);
                    self.log_prefix = Some(self.pos);
                    continue;
                }
                b'<' if rest.starts_with(b"<!") || rest.starts_with(b"<?") => {
                    // Only the current prefix determines the token's extent.
                    // Prior errors affect the verdict, never tokenization.
                    let mixed = self.has_log_prefix();
                    match self.metadata(mixed) {
                        Some(Metadata::Declaration) => {
                            *incomplete |= declaration;
                            declaration = true;
                        }
                        Some(Metadata::Opaque | Metadata::Cdata(_)) => {}
                        Some(Metadata::Invalid) => *incomplete = true,
                        Some(Metadata::Unsupported) => {
                            // No safe resynchronization point inside an
                            // unknown declaration or DTD internal subset.
                            *incomplete = true;
                            break;
                        }
                        None => {
                            // A diagnostic fragment cannot consume another
                            // line. Recover failures, never proof of a pass.
                            *incomplete = true;
                            self.pos += rest
                                .iter()
                                .position(|b| matches!(b, b'\r' | b'\n'))
                                .unwrap_or(rest.len());
                        }
                    }
                    continue;
                }
                b'<' if suite_root(rest) => return true,
                b'<' if element_start(rest) => {
                    if let Some(length) = printed_object(rest) {
                        self.pos += length;
                        self.log_prefix = Some(self.pos);
                        continue;
                    }
                    // Check the candidate's ancestors from the outermost
                    // element, including across line and attribute boundaries.
                    let Some(token) = self.next(None) else {
                        *incomplete = true;
                        break;
                    };
                    if !self.skip_diagnostic(token, incomplete) {
                        break;
                    }
                    continue;
                }
                _ if !byte.is_ascii_whitespace() => self.log_prefix = Some(self.pos),
                _ => {}
            }
            self.pos += 1;
        }
        *incomplete |= declaration;
        self.pos = self.b.len();
        false
    }

    /// A broken opener still establishes ancestry. No cases inside it are
    /// independent evidence, even when the opening '>' is missing.
    fn skip_diagnostic(&mut self, token: Tok, incomplete: &mut bool) -> bool {
        let root = match token {
            Tok::Open {
                name,
                empty,
                malformed,
                ..
            } => {
                *incomplete |= malformed || name == "testcase";
                if empty {
                    return true;
                }
                name
            }
            Tok::BrokenOpen(name) => {
                *incomplete = true;
                name
            }
            _ => {
                *incomplete = true;
                return true;
            }
        };
        let closed = !root.is_empty() && self.consume_element(&root, incomplete, None);
        *incomplete |= !closed;
        closed
    }

    /// Consume a result or diagnostic subtree, optionally collecting its text.
    /// A nested suite makes the evidence ambiguous, even if its cases pass.
    fn consume_element(
        &mut self,
        root: &str,
        incomplete: &mut bool,
        text: Option<&mut String>,
    ) -> bool {
        self.consume_until_close(root.as_bytes(), None, incomplete, text)
    }

    /// A literal lookahead can also stop at any enclosing diagnostic
    /// close. It borrows the live index without popping or copying it.
    fn consume_until_close(
        &mut self,
        root: &[u8],
        outer: Option<Diagnostic<'_>>,
        incomplete: &mut bool,
        mut text: Option<&mut String>,
    ) -> bool {
        // Every opener, even a broken one, belongs to its parent. Closing
        // an ancestor retires its entire suffix of unclosed descendants.
        // Index the nearest opener to avoid rescanning deep stacks on
        // repeated unrelated closes.
        let mut children: Vec<(String, Option<usize>)> = Vec::new();
        let mut nearest = HashMap::new();
        while let Some(token) = self.next(Some(Diagnostic {
            root,
            nearest: &nearest,
        })) {
            let child = match token {
                Tok::Open {
                    name,
                    empty,
                    malformed,
                    ..
                } => {
                    *incomplete |= malformed
                        || matches!(name.as_str(), "testsuite" | "testsuites" | "testcase");
                    if empty {
                        continue;
                    }
                    name
                }
                Tok::Close { name, .. } => {
                    let Some(&depth) = nearest.get(&name) else {
                        if matches_boundary(root, &name) || outer.is_some_and(|d| d.contains(&name))
                        {
                            *incomplete |= !children.is_empty();
                            return true;
                        }
                        *incomplete = true;
                        continue;
                    };
                    *incomplete |= depth + 1 != children.len();
                    for (child, previous) in children.drain(depth..).rev() {
                        if let Some(index) = previous {
                            nearest.insert(child, index);
                        } else {
                            nearest.remove(&child);
                        }
                    }
                    continue;
                }
                Tok::BrokenOpen(name) => {
                    *incomplete = true;
                    name
                }
                Tok::Malformed => {
                    *incomplete = true;
                    continue;
                }
                Tok::Text(t) => {
                    if let Some(out) = text.as_deref_mut() {
                        out.push_str(&t);
                    }
                    continue;
                }
            };
            let previous = nearest.insert(child.clone(), children.len());
            children.push((child, previous));
        }
        false
    }

    fn apostrophe(&self) -> bool {
        self.b[self.pos] == b'\''
            && self.pos > 0
            && self.b[self.pos - 1].is_ascii_alphanumeric()
            && self
                .b
                .get(self.pos + 1)
                .is_some_and(u8::is_ascii_alphanumeric)
    }

    /// Use the same token boundaries before and inside a suite, in logs and
    /// saved documents. Only standalone XML can span lines. A diagnostic
    /// prefix limits *every* opaque span to the rest of its line.
    fn metadata(&mut self, single_line: bool) -> Option<Metadata<'a>> {
        let rest = &self.b[self.pos..];
        let (body, end, cached): (_, &[u8], _) = if let Some(body) = rest.strip_prefix(b"<!--") {
            (body, b"-->", &mut self.ends.comment)
        } else if let Some(body) = rest.strip_prefix(b"<?") {
            (body, b"?>", &mut self.ends.instruction)
        } else if let Some(body) = rest.strip_prefix(b"<![CDATA[") {
            (body, b"]]>", &mut self.ends.cdata)
        } else {
            return Some(Metadata::Unsupported);
        };
        let start = self.b.len() - body.len();
        if *cached < start {
            *cached = find(body, end).map_or(self.b.len(), |offset| start + offset);
        }
        let content = &self.b[start..*cached];
        if *cached == self.b.len()
            || single_line && content.iter().any(|b| matches!(b, b'\r' | b'\n'))
        {
            return None;
        }
        // In ordinary log text a PI or CDATA delimiter can itself be
        // diagnostic text. Never let it mask markup as complete evidence,
        // even when another fragment supplies a terminator on this line.
        let token = match end {
            b"-->" => {
                // Tolerate flags like --gtest_output in plain text only.
                if content.contains(&b'<') && find(content, b"--").is_some() {
                    // A nested opener can own the terminator. Recover
                    // intervening report lines instead of skipping them.
                    if content.iter().any(|b| matches!(b, b'\r' | b'\n')) {
                        return None;
                    }
                    Metadata::Invalid
                } else {
                    Metadata::Opaque
                }
            }
            _ if single_line && content.contains(&b'<') => Metadata::Invalid,
            b"?>" => {
                let target = content.split(u8::is_ascii_whitespace).next()?;
                if target.is_empty()
                    || target
                        .iter()
                        .any(|b| matches!(b, b'<' | b'>' | b'?' | b'\'' | b'"'))
                    || (target == b"xml" && content.iter().any(|b| matches!(b, b'<' | b'>')))
                {
                    Metadata::Invalid
                } else if target == b"xml" {
                    Metadata::Declaration
                } else {
                    Metadata::Opaque
                }
            }
            _ => Metadata::Cdata(content),
        };
        self.pos = *cached + end.len();
        Some(token)
    }

    /// Quotes belong to one diagnostic line. A broken quote must neither
    /// swallow the next line nor establish a pass from ambiguous markup.
    fn skip_log_quote(&mut self, quote: u8) -> bool {
        let end = match quote {
            b'"' => &mut self.ends.double_quote,
            b'\'' => &mut self.ends.single_quote,
            _ => &mut self.ends.backtick,
        };
        if *end <= self.pos {
            *end = self.pos + 1 + log_quote_end(&self.b[self.pos + 1..], quote);
        }
        let closed = self.b.get(*end) == Some(&quote);
        self.pos = *end + usize::from(closed);
        closed
    }

    fn next(&mut self, diagnostic: Option<Diagnostic<'_>>) -> Option<Tok> {
        loop {
            if self.pos >= self.b.len() {
                return None;
            }
            let rest = &self.b[self.pos..];
            if rest.starts_with(b"<!") || rest.starts_with(b"<?") {
                match self.metadata(false)? {
                    Metadata::Invalid => return Some(Tok::Malformed),
                    Metadata::Unsupported => return None,
                    Metadata::Cdata(text) => {
                        return Some(Tok::Text(String::from_utf8_lossy(text).into_owned()));
                    }
                    Metadata::Declaration | Metadata::Opaque => continue,
                }
            }
            // A diagnostic can quote plain comparisons between elements.
            // Only possible markup introduces a token in that bounded span.
            if self.literal_only && rest.starts_with(b"<") && !element_start(rest) {
                self.pos += 1;
                continue;
            }
            if rest.starts_with(b"<") {
                let start = self.pos;
                let closing = rest.starts_with(b"</");
                let inner = self.consume_tag(closing, diagnostic);
                let Some(inner) = inner.filter(|tag| !tag.contains(&b'<')) else {
                    if closing || inner.is_some_and(|tag| tag.ends_with(b"/")) {
                        return Some(Tok::Malformed);
                    }
                    let prefix = &self.b[start + 1..self.pos];
                    let name = tag_name(prefix);
                    return Some(Tok::BrokenOpen(String::from_utf8_lossy(name).into_owned()));
                };
                if let Some(close) = inner.strip_prefix(b"/") {
                    let name = String::from_utf8_lossy(close).trim().to_string();
                    return Some(Tok::Close {
                        name,
                        end: self.pos as u64,
                    });
                }
                let empty = inner.ends_with(b"/");
                let inner = if empty {
                    &inner[..inner.len() - 1]
                } else {
                    inner
                };
                let text = String::from_utf8_lossy(inner);
                let (name, attrs, malformed) = parse_tag(&text);
                return Some(Tok::Open {
                    name,
                    attrs,
                    start: start as u64,
                    empty,
                    malformed,
                });
            }
            let e = find(rest, b"<").map_or(self.b.len(), |i| self.pos + i);
            let t = unescape(&String::from_utf8_lossy(&self.b[self.pos..e])).into_owned();
            self.pos = e;
            return Some(Tok::Text(t));
        }
    }

    /// Only start tags have attributes. An end tag always stops at its
    /// first '>' or before the next '<', even if it contains a stray quote.
    fn consume_tag(
        &mut self,
        closing: bool,
        diagnostic: Option<Diagnostic<'_>>,
    ) -> Option<&'a [u8]> {
        let start = self.pos + 1;
        self.pos = start;
        while let Some(&c) = self.b.get(self.pos) {
            match c {
                b'<' => return None,
                b'"' | b'\'' if !closing => self.consume_attribute(start, diagnostic, c),
                b'>' => {
                    let inner = &self.b[start..self.pos];
                    self.pos += 1;
                    return Some(inner);
                }
                _ => self.pos += 1,
            }
        }
        None
    }

    /// XML values span lines and end at the first literal delimiter.
    /// A raw '<' invalidates the value. Only then consider an escaped
    /// diagnostic containing example markup, bounded by its own line.
    fn consume_attribute(
        &mut self,
        tag_start: usize,
        diagnostic: Option<Diagnostic<'_>>,
        quote: u8,
    ) {
        let start = self.pos + 1;
        let end = if quote == b'"' {
            &mut self.ends.xml_double_quote
        } else {
            &mut self.ends.xml_single_quote
        };
        if *end < start {
            *end = self.b[start..]
                .iter()
                .position(|&b| b == quote)
                .map_or(self.b.len(), |offset| start + offset);
        }
        let literal = *end;
        let value = &self.b[start..literal];
        self.pos = (literal + 1).min(self.b.len());
        // A speculative reader never makes another speculative scan.
        if self.literal_only {
            return;
        }
        let Some(markup) = value.iter().position(|&b| b == b'<') else {
            return;
        };
        let owner = tag_name(&self.b[tag_start..start - 1]);
        let literal_end = self.pos;
        if literal < self.b.len()
            && value.iter().rev().take_while(|&&b| b == b'\\').count() % 2 == 1
        {
            self.pos = literal;
            if self.skip_log_quote(quote) && self.complete_diagnostic(owner, literal_end, quote) {
                return;
            }
        }
        let tail = &self.b[literal_end..];
        self.pos = if attribute_boundary(tail)
            && !opens_report_attribute(owner, diagnostic, value, quote, tail)
        {
            literal_end
        } else {
            start + markup
        };
    }

    /// The contested span and its enclosing diagnostic must both close
    /// on this line. No parsing or repair of the damaged prefix is needed.
    fn complete_diagnostic(&mut self, root: &[u8], literal_end: usize, quote: u8) -> bool {
        if !attribute_boundary(&self.b[self.pos..])
            || !Reader::literal(&self.b[literal_end..self.pos - 1]).complete_span(None)
        {
            return false;
        }
        if self.ends.line < self.pos {
            self.ends.line = self.b[self.pos..]
                .iter()
                .position(|b| matches!(b, b'\r' | b'\n'))
                .map_or(self.b.len(), |n| self.pos + n);
        }
        let mut r = Reader::literal(&self.b[self.pos - 1..self.ends.line]);
        let Some(tail) = r.consume_tag(false, None) else {
            return false;
        };
        if tail.contains(&b'<') {
            return false;
        }
        if tail.ends_with(b"/") {
            // A quoted '/>' in ordinary text is not an empty element.
            return r.b[r.pos..].trim_ascii_start().first() != Some(&quote);
        }
        r.complete_span(Some(root))
    }

    fn literal(b: &'a [u8]) -> Self {
        Self {
            b,
            literal_only: true,
            ..Self::default()
        }
    }

    /// Elements opened in the span must balance. A diagnostic body must
    /// reach its own close. In a quotation a foreign close can finish an
    /// example from the opaque prefix, never a report.
    fn complete_span(&mut self, body: Option<&[u8]>) -> bool {
        let mut saw_element = false;
        let mut elements = Vec::new();
        while let Some(token) = self.next(None) {
            match token {
                Tok::Open {
                    malformed: true, ..
                } => return false,
                Tok::Open { name, empty, .. } => {
                    saw_element = true;
                    if !empty {
                        elements.push(name);
                    }
                }
                Tok::Close { name, .. } => match elements.pop() {
                    Some(open) if open != name => return false,
                    None if body.is_some() => return body == Some(name.as_bytes()),
                    None if report_element(name.as_bytes()) => return false,
                    _ => {}
                },
                Tok::Malformed | Tok::BrokenOpen(_) => return false,
                Tok::Text(_) => {}
            }
        }
        body.is_none() && saw_element && elements.is_empty() && self.pos == self.b.len()
    }
}

fn tag_name(tag: &[u8]) -> &[u8] {
    tag.split(u8::is_ascii_whitespace)
        .next()
        .unwrap_or_default()
}

fn matches_boundary(open: &[u8], close: &str) -> bool {
    #[cfg(test)]
    BOUNDARY_COMPARISONS.with(|count| count.set(count.get() + 1));
    open == close.as_bytes()
}

#[cfg(test)]
thread_local! {
    static BOUNDARY_COMPARISONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[test]
fn unmatched_attribute_closes_use_bounded_name_comparisons() {
    let fragment = r#"<p a="</other><testcase name="> text">"#;
    let comparisons = [1024, 2048].map(|n| {
        let xml = format!(
            "<testsuite><detail>{}</detail></testsuite>",
            fragment.repeat(n)
        );
        BOUNDARY_COMPARISONS.set(0);
        let parsed = parse(xml.as_bytes(), None);
        assert!(parsed.incomplete_xml && parsed.tests.is_empty());
        BOUNDARY_COMPARISONS.get()
    });
    for (n, count) in [1024, 2048].into_iter().zip(comparisons) {
        // Compare the owner and outer root per fragment, plus the final
        // live root close. Child membership uses the nearest-opener index.
        assert!((n..=2 * n + 1).contains(&count), "{comparisons:?}");
    }
}

/// Preserve the first close of the damaged element or an ancestor before
/// a paired report attribute. The live stack still decides whether that
/// report is an example inside an outer diagnostic.
fn opens_report_attribute(
    owner: &[u8],
    diagnostic: Option<Diagnostic<'_>>,
    value: &[u8],
    quote: u8,
    tail: &[u8],
) -> bool {
    if !value.trim_ascii_end().ends_with(b"=") {
        return false;
    }
    let Some(start) = value.iter().rposition(|&b| b == b'<') else {
        return false;
    };
    let tag = &value[start + 1..];
    if !report_attribute_pending(tag) {
        return false;
    }
    let mut ignored = false;
    tail.iter()
        .position(|&b| b == quote || b == b'<')
        .is_some_and(|i| tail[i] == quote && attribute_boundary(&tail[i + 1..]))
        && Reader::literal(&value[..start]).consume_until_close(
            owner,
            diagnostic,
            &mut ignored,
            None,
        )
}

/// Consume complete attributes up to the disputed quote. A '>' or '/>'
/// inside a value is ordinary data. Outside a value it ends the opener.
fn report_attribute_pending(tag: &[u8]) -> bool {
    let name = tag_name(tag);
    if !report_element(name) {
        return false;
    }
    let mut rest = &tag[name.len()..];
    while let Some(value) = attribute_start(rest) {
        let Some((&quote, body)) = value.split_first() else {
            return true;
        };
        if !matches!(quote, b'"' | b'\'') {
            return false;
        }
        let Some(end) = body.iter().position(|&b| b == quote) else {
            return false;
        };
        rest = &body[end + 1..];
    }
    false
}

fn report_element(name: &[u8]) -> bool {
    matches!(
        name,
        b"testsuites" | b"testsuite" | b"testcase" | b"failure" | b"error" | b"skipped"
    )
}

/// A recovered delimiter must lead to a tag end or next key.
fn attribute_boundary(rest: &[u8]) -> bool {
    let tail = rest.trim_ascii_start();
    tail.starts_with(b">") || tail.starts_with(b"/>") || attribute_start(rest).is_some()
}

fn attribute_start(rest: &[u8]) -> Option<&[u8]> {
    let tail = rest.trim_ascii_start();
    let key = tail
        .iter()
        .take_while(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b':' | b'.' | b'-' | 128..=255)
        })
        .count();
    if tail.len() == rest.len() || key == 0 {
        return None;
    }
    Some(
        tail[key..]
            .trim_ascii_start()
            .strip_prefix(b"=")?
            .trim_ascii_start(),
    )
}

/// A possible XML name or closing tag, excluding log text such as "elapsed < 1s".
fn element_start(rest: &[u8]) -> bool {
    matches!(
        rest.get(1),
        Some(b'a'..=b'z' | b'A'..=b'Z' | b'_' | b':' | b'/' | 128..=255)
    )
}

/// Stop at the first unescaped delimiter or the end of the line.
fn log_quote_end(body: &[u8], quote: u8) -> usize {
    let mut escaped = false;
    for (i, &byte) in body.iter().enumerate() {
        if matches!(byte, b'\r' | b'\n') || (!escaped && byte == quote) {
            return i;
        }
        escaped = !escaped && byte == b'\\';
    }
    body.len()
}

/// A backtick is text only inside a complete Python string. The only nested
/// brackets are local names and a bound method's receiver.
fn printed_object(rest: &[u8]) -> Option<usize> {
    let mut end = 1;
    let mut receiver = false;
    loop {
        match *rest.get(end)? {
            b'>' => break,
            b'<' if !receiver
                && rest.starts_with(b"<bound method ")
                && rest[..end].ends_with(b" of ") =>
            {
                receiver = true;
                end += 1;
            }
            b'<' => {
                let local: [&[u8]; 2] = [b"<locals>", b"<lambda>"];
                end += local
                    .iter()
                    .find(|name| rest[end..].starts_with(name))?
                    .len();
            }
            b'\r' | b'\n' | b'=' => return None,
            _ => end += 1,
        }
    }
    // The name ends where a tag's name ends: at any white space (see parse_tag).
    let object = std::str::from_utf8(&rest[1..end]).ok()?;
    let (name, value) = object.split_once(char::is_whitespace)?;
    let name_fragment = |name: &str| {
        !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | ':'))
    };
    let is_report = |name: &str| report_element(name.trim_end_matches(':').as_bytes());
    let is_name = |name: &str| name_fragment(name) && !is_report(name);
    fn address_prefix(text: &str) -> Option<&str> {
        let (before, address) = text.rsplit_once(" at 0x")?;
        (!address.is_empty() && address.bytes().all(|b| b.is_ascii_hexdigit())).then_some(before)
    }
    let quote = |c| matches!(c, '"' | '\'');
    let is_quoted = |text: &str, allow_opposite: bool| {
        ['"', '\''].iter().any(|&q| {
            text.strip_prefix(q).is_some_and(|body| {
                let end = log_quote_end(body.as_bytes(), q as u8);
                end + 1 == body.len() && (allow_opposite || !body[..end].contains(quote))
            })
        })
    };
    if receiver {
        let (method, instance) = object.strip_prefix("bound method ")?.split_once(" of <")?;
        let qualified =
            |name: &str| !is_report(name) && name.split(".<locals>.").all(name_fragment);
        let valid_receiver = if let Some(class) = instance.strip_prefix("class ") {
            is_quoted(class, false) && qualified(&class[1..class.len() - 1])
        } else {
            qualified(address_prefix(instance)?.strip_suffix(" object")?)
        };
        return (qualified(method) && valid_receiver && rest.get(end + 1) == Some(&b'>'))
            .then_some(end + 2);
    }
    if name == "built-in" {
        return is_name(value.strip_prefix("function ")?).then_some(end + 1);
    }
    if !name.split('|').all(is_name) || (name.contains('|') && !name.ends_with(':')) {
        return None;
    }
    let printed = match name {
        "class" | "enum" => is_quoted(value, false),
        "module" => {
            value
                .strip_suffix(" (built-in)")
                .is_some_and(|module| is_quoted(module, false))
                || value.split_once(" from ").is_some_and(|(module, file)| {
                    is_quoted(module, false) && is_quoted(file, false)
                })
        }
        _ if name.ends_with(':') => {
            let digits = value.strip_prefix('-').unwrap_or(value);
            value == "None"
                || is_quoted(value, true)
                || !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
        }
        _ => address_prefix(object).is_some_and(|before| !before.contains(['"', '\'', '`'])),
    };
    printed.then_some(end + 1)
}

/// The retry's log can print an example suite with the name of a test that failed.
#[test]
fn text_that_is_no_printed_object_keeps_an_earlier_failure() {
    let suite = |case: &str| format!("<testsuite>{case}</testsuite>");
    let failed = suite(r#"<testcase name="x"><failure/></testcase>"#);
    let failed = parse(failed.as_bytes(), None);
    let passed = suite(r#"<testcase name="x"/>"#);
    for (prefix, complete) in [
        ("<function f at 0x7f00>", true),
        ("<testcase<lambda> at 0x7f00>", false),
        ("<testcase\u{a0}at 0x7f00>", false),
        ("<testcase\u{a0}object at 0x7f00>", false),
        ("<wrapper 1oops>", false),
        ("<wrapper 1 \"unfinished>", false),
        ("<wrapper 1>", false),
        ("<wrapper 'text'>", false),
        ("<wrapper \"unfinished at 0x7f00>", false),
        ("<wrapper `unfinished at 0x7f00>", false),
        ("<wrapper at 0x7f00oops>", false),
        ("<wrapper: 1oops>", false),
        ("<class 'int' \"unfinished>", false),
        ("<testcase: 1>", false),
        ("<\u{a0}testcase at 0x7f00>", false),
        ("<class<lambda>\"unfinished 'int'>", false),
        ("<function t.<locals>.<lambda> at 0x7f00>", true),
        ("<Token.TICK: '`'>", true),
        (r#"<Token.QUOTE: "'\\">"#, true),
        (
            "<bound method Graph.distribute of <class 'tests.Graph'>>",
            true,
        ),
        (
            "<bound method make.<locals>.Graph.distribute of <tests.make.<locals>.Graph object at 0x7f00>>",
            true,
        ),
        (
            "<bound method error.<locals>.Graph.run of <tests.error.<locals>.Graph object at 0x7f00>>",
            true,
        ),
        (
            "<bound method Graph.run of <testcase.<locals>.Graph object at 0x7f00>>",
            true,
        ),
    ] {
        for space in ["", "\n"] {
            let log = format!("{prefix}{space}{passed}");
            let retry = parse(log.as_bytes(), None);
            assert_eq!(!retry.incomplete_xml, complete, "{log}");
            assert_eq!(failed.xml_failures_covered_by(&retry), complete, "{log}");
        }
    }
}

#[test]
fn malformed_attributes_cannot_clear_a_failed_case() {
    let first = br#"<testsuite><testcase name="x"><failure/></testcase></testsuite>"#;
    for source in [None, Some("artifacts/junit.xml")] {
        let failed = parse(first, source);
        assert!(failed.has_failed());
        assert!(!failed.incomplete_xml);

        for input in [
            br#"<testsuite><testcase name="x" status=skipped/></testsuite>"#.as_slice(),
            br#"<failure 'int'/><testsuite><testcase name="x"/></testsuite>"#,
            br#"<failure'int'/><testsuite><testcase name="x"/></testsuite>"#,
            br#"<failure=1/><testsuite><testcase name="x"/></testsuite>"#,
            br#"<testcase//><testsuite><testcase name="x"/></testsuite>"#,
            br#"<testsuite>< /><testcase name="x"/></testsuite>"#,
        ] {
            let retry = parse(input, source);
            assert!(retry.incomplete_xml);
            assert!(retry.tests.is_empty());
            assert!(!failed.xml_failures_covered_by(&retry));
        }

        let skipped = parse(
            br#"<testsuite><testcase name="x" status="skipped"/></testsuite>"#,
            source,
        );
        assert!(!skipped.incomplete_xml);
        assert_eq!(skipped.tests.len(), 1);
        assert_eq!(skipped.tests[0].outcome, Outcome::Skip);
        assert!(!failed.xml_failures_covered_by(&skipped));

        let passed = parse(br#"<testsuite><testcase name="x"/></testsuite>"#, source);
        assert!(!passed.incomplete_xml);
        assert!(failed.xml_failures_covered_by(&passed));
    }
}

#[test]
fn quotes_between_objects_hide_the_retry_report() {
    let failed = parse(
        br#"<testsuite><testcase name="x"><failure/></testcase></testsuite>"#,
        None,
    );
    for log in [
        br#"<a ` at 0x0><testsuite><testcase name="x"/></testsuite>` `<b ` at 0x1>"#.as_slice(),
        br#"<Token.QUOTE: "'\"><testsuite><testcase name="x"/></testsuite><Token.QUOTE: "ok">"#,
    ] {
        let retry = parse(log, None);
        assert!(!failed.xml_failures_covered_by(&retry));
    }
}

fn suite_root(rest: &[u8]) -> bool {
    let Some(tail) = rest.strip_prefix(b"<testsuite") else {
        return false;
    };
    tail.strip_prefix(b"s")
        .unwrap_or(tail)
        .first()
        .is_none_or(|b| b.is_ascii_whitespace() || matches!(b, b'/' | b'>'))
}

fn parse_tag(t: &str) -> (String, Vec<(String, String)>, bool) {
    let t = t.trim();
    let (name, mut rest) = t.split_once(|c: char| c.is_whitespace()).unwrap_or((t, ""));
    let mut attrs = Vec::new();
    if name.is_empty() || name.contains(['=', '"', '\'', '/', '>']) {
        return (name.to_owned(), attrs, true);
    }
    loop {
        rest = rest.trim_start();
        let Some(eq) = rest.find('=') else { break };
        let key = rest[..eq].trim_end();
        if key.is_empty()
            || key.contains(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '/' | '>'))
        {
            break;
        }
        let after = rest[eq + 1..].trim_start();
        let Some(q) = after.chars().next().filter(|c| *c == '"' || *c == '\'') else {
            break;
        };
        let body = &after[1..];
        let Some(close) = body.find(q) else { break };
        attrs.push((key.to_owned(), attribute_value(&body[..close])));
        rest = &body[close + 1..];
    }
    (name.to_string(), attrs, !rest.is_empty())
}

/// XML 1.0 normalizes line endings first, then replaces each literal
/// whitespace character with a space. Character references retain their
/// exact values. Work on the attribute alone to preserve raw byte ranges.
fn attribute_value(raw: &str) -> String {
    if !raw.contains(['\r', '\n', '\t']) {
        return unescape(raw).into_owned();
    }
    let normalized = raw.replace("\r\n", " ").replace(['\r', '\n', '\t'], " ");
    unescape(&normalized).into_owned()
}
