//! `junit`, `catch2`: JUnit XML (`<testcase>` with `<failure>`, `<error>` or `<skipped>`),
//! as CTest's `--output-junit`, Catch2's `--reporter junit` and GoogleTest's
//! `--gtest_output=xml` write it. A small reader of its own: elements, attributes, text,
//! CDATA, comments and entity references; anything else is skipped.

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
    let mut r = Reader { b: xml, pos: 0 };
    if source.is_none() && !r.seek_report(&mut p.incomplete_xml) {
        return p;
    }
    let mut elements = Vec::new();
    let mut suite = false;
    let mut suite_id = None;
    let mut parents = Vec::new();
    let mut case: Option<Case> = None;
    // An open `<failure>`/`<error>`/`<skipped>`: outcome, message, type, and its text so
    // far, apart from the case's message (a second failure must not touch the first's).
    let mut in_result: Option<(Outcome, String, String, String)> = None;
    while let Some(tok) = r.next() {
        // Check nesting independently of case extraction so a broken tail
        // cannot hide a failure from a completed case.
        match &tok {
            Tok::Open { name, empty, .. } => {
                suite |= matches!(name.as_str(), "testsuite" | "testsuites");
                if !empty {
                    elements.push(name.clone());
                }
            }
            Tok::Close { name, .. } => p.incomplete_xml |= elements.pop().as_ref() != Some(name),
            Tok::Text(_) => {}
        }
        match tok {
            Tok::Open {
                name,
                attrs,
                start,
                empty,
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
                "testsuite" | "testsuites" => {
                    suite_id = parents.pop().flatten();
                }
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
        if source.is_none() && suite && elements.is_empty() {
            if !r.seek_report(&mut p.incomplete_xml) {
                break;
            }
            suite = false;
        }
    }
    // The reader leaves pos at the start of any unterminated token.
    p.incomplete_xml |=
        r.pos != xml.len() || !elements.is_empty() || case.is_some() || in_result.is_some();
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
    fn finish(self, source: Option<&str>) -> TestCase {
        TestCase {
            xml_id: self.id,
            name: self.name,
            outcome: self.outcome,
            message: clip(self.message.trim()),
            start: self.start,
            end: self.end,
            source: source.map(String::from),
            group: None,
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
}

impl Reader<'_> {
    /// Locate the next suite root without tokenizing log noise.
    fn seek_report(&mut self, incomplete: &mut bool) -> bool {
        static START: std::sync::LazyLock<regex::bytes::Regex> = std::sync::LazyLock::new(|| {
            regex::bytes::Regex::new(r"(?-u:<!--|<\?xml(?:\s|\?|$)|<testsuites?(?:[\s/>]|$))")
                .expect("JUnit report start")
        });
        let mut declaration = false;
        while let Some(m) = START.find_at(self.b, self.pos) {
            let noise = &self.b[self.pos..m.start()];
            self.pos = m.start();
            // A declaration promises a root but does not end the mixed
            // stream. Diagnostics can still intervene before that root.
            if m.as_bytes().starts_with(b"<?xml") {
                *incomplete |= declaration;
                declaration = true;
                let rest = &self.b[self.pos + b"<?xml".len()..];
                let end = rest.iter().position(|b| matches!(b, b'<' | b'>'));
                if let Some(i) = end
                    && rest[i] == b'>'
                    && rest[..i].ends_with(b"?")
                {
                    self.pos += b"<?xml".len() + i + 1;
                } else {
                    *incomplete = true;
                    self.pos = m.end();
                }
                continue;
            }
            if m.as_bytes() != b"<!--" {
                return true;
            }
            // An opener in a quoted diagnostic is literal, regardless of
            // how much of the comment the diagnostic quotes.
            let prefix = noise
                .rsplit(|b| matches!(b, b'\r' | b'\n'))
                .next()
                .unwrap_or_default()
                .trim_ascii();
            if in_quote(prefix) {
                self.pos = m.end();
                continue;
            }
            // In mixed log text a fragment on one line must not consume
            // a report on another. Only a standalone opener can introduce
            // a multiline example with markup outside an XML document.
            if self.skip_comment().is_none_or(|body| {
                !prefix.is_empty()
                    && body.contains(&b'<')
                    && body.iter().any(|b| matches!(b, b'\r' | b'\n'))
            }) {
                *incomplete = true;
                self.pos = m.end();
            }
        }
        *incomplete |= declaration;
        self.pos = self.b.len();
        false
    }

    /// In XML the first double hyphen must close the comment. Tolerate
    /// flags like --gtest_output in plain text, but never skip markup in
    /// such a malformed comment (including a nested comment opener).
    fn skip_comment(&mut self) -> Option<&[u8]> {
        let body = self.pos + b"<!--".len();
        let mut markup = false;
        let mut malformed = false;
        for (offset, bytes) in self.b[body..].windows(3).enumerate() {
            if bytes == b"-->" {
                self.pos = body + offset + 3;
                return Some(&self.b[body..body + offset]);
            }
            markup |= bytes[0] == b'<';
            malformed |= bytes.starts_with(b"--");
            if markup && malformed {
                return None;
            }
        }
        None
    }

    fn next(&mut self) -> Option<Tok> {
        loop {
            if self.pos >= self.b.len() {
                return None;
            }
            let rest = &self.b[self.pos..];
            if rest.starts_with(b"<!--") {
                self.skip_comment()?;
                continue;
            }
            if rest.starts_with(b"<![CDATA[") {
                let s = self.pos + 9;
                let e = s + find(&self.b[s..], b"]]>")?;
                self.pos = e + 3;
                return Some(Tok::Text(
                    String::from_utf8_lossy(&self.b[s..e]).into_owned(),
                ));
            }
            if rest.starts_with(b"<?") || rest.starts_with(b"<!") {
                self.skip_past(if rest.starts_with(b"<?") { b"?>" } else { b">" })?;
                continue;
            }
            if rest.starts_with(b"</") {
                let s = self.pos + 2;
                let e = s + find(&self.b[s..], b">")?;
                let name = String::from_utf8_lossy(&self.b[s..e]).trim().to_string();
                self.pos = e + 1;
                return Some(Tok::Close {
                    name,
                    end: self.pos as u64,
                });
            }
            if rest.starts_with(b"<") {
                let start = self.pos as u64;
                let e = self.tag_end(self.pos + 1)?;
                let inner = &self.b[self.pos + 1..e];
                self.pos = e + 1;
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
    fn tag_end(&self, mut i: usize) -> Option<usize> {
        let mut quote = None;
        while i < self.b.len() {
            let c = self.b[i];
            match quote {
                Some(q) if c == q => quote = None,
                Some(_) => {}
                None if c == b'"' || c == b'\'' => quote = Some(c),
                None if c == b'>' => return Some(i),
                None => {}
            }
            i += 1;
        }
        None
    }

    fn skip_past(&mut self, end: &[u8]) -> Option<()> {
        self.pos += find(&self.b[self.pos..], end)? + end.len();
        Some(())
    }
}

/// Only examine the log text on this line since the previous XML token.
/// A single quote inside a word (as in "wasn't") is an apostrophe.
fn in_quote(prefix: &[u8]) -> bool {
    let mut quote = None;
    let mut escaped = false;
    for (i, &b) in prefix.iter().enumerate() {
        if escaped {
            escaped = false;
        } else if b == b'\\' && quote.is_some() {
            escaped = true;
        } else if quote == Some(b) {
            quote = None;
        } else if quote.is_none()
            && matches!(b, b'"' | b'\'' | b'`')
            && !(b == b'\'' && i > 0 && prefix[i - 1].is_ascii_alphanumeric())
        {
            quote = Some(b);
        }
    }
    quote.is_some()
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
        attrs.push((key, attribute_value(&body[..close])));
        rest = &body[close + 1..];
    }
    (name.to_string(), attrs)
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
