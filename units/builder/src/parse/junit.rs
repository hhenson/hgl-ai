//! `junit`, `catch2`: JUnit XML (`<testcase>` with `<failure>`, `<error>` or `<skipped>`),
//! as CTest's `--output-junit`, Catch2's `--reporter junit` and GoogleTest's
//! `--gtest_output=xml` write it. A small reader of its own: elements, attributes, text,
//! CDATA, comments and entity references; anything else is skipped.

use super::xml::unescape;
use super::{Found, Outcome, Parsed, Severity, TestCase, clip};

pub fn parse(xml: &[u8], source: Option<&str>) -> Parsed {
    let mut p = Parsed::default();
    // In a log, the report starts at its declaration or its first element.
    let from = find(xml, b"<?xml")
        .or_else(|| find(xml, b"<testsuite"))
        .unwrap_or(xml.len());
    let mut r = Reader {
        b: xml,
        pos: from,
        cut: false,
    };
    // The report's own elements that are open, and whether it has any element.
    let mut open: Vec<String> = Vec::new();
    let mut any = false;
    // The input ended inside the start tag of one of them.
    let mut began = false;
    let mut case: Option<Case> = None;
    // An open `<failure>`/`<error>`/`<skipped>`: outcome, message, type, and its text so
    // far, apart from the case's message (a second failure must not touch the first's).
    let mut in_result: Option<(Outcome, String, String, String)> = None;
    while let Some(tok) = r.next() {
        // The input ended inside this tag, so it says nothing certain.
        if r.cut && !matches!(tok, Tok::Text(_)) {
            began = matches!(&tok, Tok::Open { name, .. } if report_element(name));
            break;
        }
        match &tok {
            Tok::Open { name, empty, .. } => {
                any = true;
                if !empty && report_element(name) {
                    open.push(name.clone());
                }
            }
            Tok::Close { name, .. } => {
                // Only the innermost one can end. Wrong nesting leaves elements open, which
                // is told as an incomplete report.
                if open.last() == Some(name) {
                    open.pop();
                }
            }
            Tok::Text(_) => {}
        }
        match tok {
            Tok::Open {
                name,
                attrs,
                start,
                empty,
            } => match name.as_str() {
                "testcase" => {
                    let n = attr(&attrs, "name").unwrap_or_default();
                    let class = attr(&attrs, "classname").unwrap_or_default();
                    // Catch2 names its program here. Two programs that write to one
                    // log can each have a test of one name.
                    let program = class.strip_suffix(".global").filter(|p| !p.is_empty());
                    let group = program.map(String::from);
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
                        name: full,
                        group,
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
                        p.tests.push(c.finish(source));
                    } else {
                        case = Some(c);
                    }
                }
                "failure" | "error" | "skipped" if case.is_some() => {
                    let outcome = if name == "skipped" {
                        Outcome::Skip
                    } else {
                        Outcome::Fail
                    };
                    let msg = attr(&attrs, "message").unwrap_or_default();
                    let kind = attr(&attrs, "type").unwrap_or_default();
                    if empty {
                        apply(case.as_mut(), outcome, &msg, &kind, "");
                    } else {
                        in_result = Some((outcome, msg, kind, String::new()));
                    }
                }
                _ => {}
            },
            Tok::Text(t) => {
                if let Some((_, _, _, text)) = in_result.as_mut() {
                    text.push_str(&t);
                }
            }
            Tok::Close { name, end } => match name.as_str() {
                "failure" | "error" | "skipped" => {
                    if let Some((outcome, msg, kind, text)) = in_result.take() {
                        apply(case.as_mut(), outcome, &msg, &kind, &text);
                    }
                }
                "testcase" => {
                    if let Some(mut c) = case.take() {
                        c.end = end;
                        p.tests.push(c.finish(source));
                    }
                }
                _ => {}
            },
        }
    }
    if from == xml.len() && source.is_some() {
        let mut f = Found::new(Severity::Error, "the report is not JUnit XML", 0, 0);
        f.source = source.map(String::from);
        p.errors.push(f);
    } else if began || !open.is_empty() || (source.is_some() && (r.cut || !any)) {
        // The writer died or was stopped. What came before still counts.
        if let Some((outcome, msg, kind, text)) = in_result.take() {
            apply(case.as_mut(), outcome, &msg, &kind, &text);
        }
        let mut why = String::from("the JUnit report is incomplete");
        let mut start = from as u64;
        if let Some(c) = case {
            start = c.start;
            why.push_str(&format!(": it ends in the test {}", c.name));
            if c.outcome == Outcome::Fail && !c.message.is_empty() {
                why.push_str(&format!(", which failed: {}", c.message));
            }
        }
        let mut f = Found::new(Severity::Error, why, start, xml.len() as u64);
        f.source = source.map(String::from);
        p.errors.push(f);
    }
    p
}

fn report_element(name: &str) -> bool {
    matches!(name, "testsuites" | "testsuite" | "testcase")
}

struct Case {
    name: String,
    group: Option<String>,
    outcome: Outcome,
    message: String,
    start: u64,
    end: u64,
}

impl Case {
    fn finish(self, source: Option<&str>) -> TestCase {
        TestCase {
            name: self.name,
            outcome: self.outcome,
            message: clip(self.message.trim()),
            start: self.start,
            end: self.end,
            source: source.map(String::from),
            group: self.group,
        }
    }
}

/// Record a `<failure>`/`<error>`/`<skipped>`: its message attribute, else the first
/// lines of its text, and a Catch2 `at file:line` when the text has one.
fn apply(c: Option<&mut Case>, outcome: Outcome, msg: &str, kind: &str, text: &str) {
    let Some(c) = c else { return };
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
    Open {
        name: String,
        attrs: Vec<(String, String)>,
        start: u64,
        empty: bool,
    },
    Close {
        name: String,
        end: u64,
    },
    Text(String),
}

struct Reader<'a> {
    b: &'a [u8],
    pos: usize,
    /// The input ended inside a tag, a comment or CDATA.
    cut: bool,
}

impl Reader<'_> {
    fn next(&mut self) -> Option<Tok> {
        loop {
            if self.pos >= self.b.len() {
                return None;
            }
            let rest = &self.b[self.pos..];
            if rest.starts_with(b"<!--") {
                self.skip_past(b"-->");
                continue;
            }
            if rest.starts_with(b"<![CDATA[") {
                let s = self.pos + 9;
                let e = self.end_from(s, b"]]>");
                self.pos = (e + 3).min(self.b.len());
                return Some(Tok::Text(
                    String::from_utf8_lossy(&self.b[s..e]).into_owned(),
                ));
            }
            if rest.starts_with(b"<?") || rest.starts_with(b"<!") {
                self.skip_past(b">");
                continue;
            }
            if rest.starts_with(b"</") {
                let s = self.pos + 2;
                let e = self.end_from(s, b">");
                let name = String::from_utf8_lossy(&self.b[s..e]).trim().to_string();
                self.pos = (e + 1).min(self.b.len());
                return Some(Tok::Close {
                    name,
                    end: self.pos as u64,
                });
            }
            if rest.starts_with(b"<") {
                let start = self.pos as u64;
                let e = self.tag_end(self.pos + 1);
                self.cut |= e == self.b.len();
                let inner = &self.b[self.pos + 1..e];
                self.pos = (e + 1).min(self.b.len());
                let empty = inner.ends_with(b"/");
                let inner = if empty {
                    &inner[..inner.len() - 1]
                } else {
                    inner
                };
                let text = String::from_utf8_lossy(inner);
                let (name, attrs) = parse_tag(&text);
                return Some(Tok::Open {
                    name,
                    attrs,
                    start,
                    empty,
                });
            }
            let e = find(rest, b"<").map_or(self.b.len(), |i| self.pos + i);
            let t = unescape(&String::from_utf8_lossy(&self.b[self.pos..e])).into_owned();
            self.pos = e;
            return Some(Tok::Text(t));
        }
    }

    /// The `>` that ends a start tag, past quoted attribute values.
    fn tag_end(&self, mut i: usize) -> usize {
        let mut quote = None;
        while i < self.b.len() {
            let c = self.b[i];
            match quote {
                Some(q) if c == q => quote = None,
                Some(_) => {}
                None if c == b'"' || c == b'\'' => quote = Some(c),
                None if c == b'>' => return i,
                None => {}
            }
            i += 1;
        }
        self.b.len()
    }

    fn skip_past(&mut self, end: &[u8]) {
        self.pos = (self.end_from(self.pos, end) + end.len()).min(self.b.len());
    }

    /// Where `end` is next, else the end of the input, which cut it off.
    fn end_from(&mut self, from: usize, end: &[u8]) -> usize {
        let at = find(&self.b[from..], end);
        self.cut |= at.is_none();
        at.map_or(self.b.len(), |i| from + i)
    }
}

fn parse_tag(t: &str) -> (String, Vec<(String, String)>) {
    let t = t.trim();
    let (name, mut rest) = t.split_once(|c: char| c.is_whitespace()).unwrap_or((t, ""));
    let mut attrs = Vec::new();
    loop {
        rest = rest.trim_start();
        let Some(eq) = rest.find('=') else { break };
        let key = rest[..eq].trim().to_string();
        let after = rest[eq + 1..].trim_start();
        let Some(q) = after.chars().next().filter(|c| *c == '"' || *c == '\'') else {
            break;
        };
        let body = &after[1..];
        let Some(close) = body.find(q) else { break };
        attrs.push((key, unescape(&body[..close]).into_owned()));
        rest = &body[close + 1..];
    }
    (name.to_string(), attrs)
}
