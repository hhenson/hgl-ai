//! References to issues in the texts that the owner reads: `repo#n` becomes a link to the forge
//! that `[owner] forge_url` names, and a bare `#n`, which names no repository, is refused in
//! a question. Code, addresses and the links that a text has already stay as they are.

use std::{collections::BTreeSet, ops::Range};

use crate::model::{CLIPPED, SHORTENED, Thread, parse_issue};

/// Bytes in which a link of Markdown ends. A longer one is read as plain text, so that a text
/// of brackets alone takes no long time.
const LINK_MAX: usize = 1024;
/// What the name of a worker's seat has before its repository: `impl-demo#12` is no issue.
const WORKERS: [&str; 5] = ["impl-", "review-", "debug-", "test-", "pin-"];

/// One `repo#n`, or `#n` with no repository.
struct Reference {
    at: Range<usize>,
    bare: bool,
    /// It stands in a heading.
    heading: bool,
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"-_.".contains(&b)
}

/// How many bytes `b` stand at the start of `s`.
fn run(s: &str, b: u8) -> usize {
    s.bytes().take_while(|c| *c == b).count()
}

/// The end of the line that `at` is in, after its line break.
fn line_end(text: &str, at: usize) -> usize {
    text[at..].find('\n').map_or(text.len(), |n| at + n + 1)
}

/// The end of the fenced code that begins with the line at `at`; without a closing fence it is
/// the end of the text.
fn fenced(text: &str, at: usize) -> Option<usize> {
    let fence = |at: usize| {
        let line = text[at..line_end(text, at)].trim_end();
        let indent = run(line, b' ');
        let line = &line[indent..];
        let mark = *line.as_bytes().first()?;
        let long = run(line, mark);
        let is = indent <= 3 && b"`~".contains(&mark) && long >= 3;
        is.then(|| (mark, long, &line[long..]))
    };
    let (mark, long, info) = fence(at)?;
    if mark == b'`' && info.contains('`') {
        return None;
    }
    let mut next = line_end(text, at);
    while next < text.len() {
        let end = line_end(text, next);
        if fence(next).is_some_and(|(m, n, rest)| m == mark && n >= long && rest.is_empty()) {
            return Some(end);
        }
        next = end;
    }
    Some(text.len())
}

/// Whether the line at `at` is a heading: one to six `#` and a space.
fn is_heading(text: &str, at: usize) -> bool {
    let line = &text[at..line_end(text, at)];
    let indent = run(line, b' ');
    let marks = run(&line[indent..], b'#');
    indent <= 3
        && (1..=6).contains(&marks)
        && line[indent + marks..].starts_with(char::is_whitespace)
}

/// The end of the code that the backticks at `at` begin, in their own paragraph.
fn code(text: &str, at: usize) -> Option<usize> {
    let long = run(&text[at..], b'`');
    let mut next = at + long;
    let end = text[next..].find("\n\n").map_or(text.len(), |n| next + n);
    while let Some(n) = text[next..end].find('`') {
        next += n;
        let there = run(&text[next..], b'`');
        next += there;
        if there == long {
            return Some(next);
        }
    }
    None
}

/// The end of what the bracket at `at` opens, with the brackets inside it.
fn closed(text: &str, at: usize) -> Option<usize> {
    let b = text.as_bytes();
    let (open, close) = match b[at] {
        b'(' => (b'(', b')'),
        _ => (b'[', b']'),
    };
    let (mut depth, mut i) = (0usize, at);
    while i < b.len().min(at + LINK_MAX) {
        match b[i] {
            b'\\' => i += 1,
            b'\n' if b.get(i + 1) == Some(&b'\n') => return None,
            c if c == open => depth += 1,
            c if c == close => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// The end of the link at `at`: `[text](address)`, `[text][name]`, or the name of `[name]: address`.
fn link(text: &str, at: usize) -> Option<usize> {
    let end = closed(text, at)?;
    match text.as_bytes().get(end)? {
        b'(' | b'[' => closed(text, end),
        b':' => Some(end),
        _ => None,
    }
}

/// The end of `#n` at `at`, where it is a whole number and nothing of it was cut.
fn number(text: &str, at: usize) -> Option<usize> {
    let rest = text[at..].strip_prefix('#')?;
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    let after = &rest[digits..];
    let mut next = after.chars();
    let goes_on = match next.next() {
        Some('.') => next.next().is_some_and(|c| c.is_ascii_digit()),
        Some(c) => c.is_alphanumeric() || matches!(c, '_' | '\u{2026}'),
        None => false,
    };
    let cut = [CLIPPED, SHORTENED].iter().any(|s| after.starts_with(s));
    let whole = (1..=19).contains(&digits) && !rest.starts_with('0') && !goes_on && !cut;
    whole.then_some(at + 1 + digits)
}

/// Each reference in `text`, but for those in code, in an address and in a link.
fn references(text: &str) -> Vec<Reference> {
    let b = text.as_bytes();
    let (mut out, mut i, mut heading) = (Vec::new(), 0, false);
    let mut block = text;
    while i < b.len() {
        if i == 0 || b[i - 1] == b'\n' {
            if let Some(end) = fenced(text, i) {
                i = end;
                continue;
            }
            heading = is_heading(text, i);
            // A heading is one line, and nothing that begins in it goes on in the next.
            block = match heading {
                true => &text[..line_end(text, i)],
                false => text,
            };
        }
        match b[i] {
            b'\\' if b.get(i + 1).is_some_and(u8::is_ascii_punctuation) => i += 2,
            b'`' => i = code(block, i).unwrap_or_else(|| i + run(&text[i..], b'`')),
            b'[' => i = link(block, i).unwrap_or(i + 1),
            c if is_word(c) || c == b'#' => {
                let start = i;
                while i < b.len() && is_word(b[i]) {
                    i += 1;
                }
                if text[i..].starts_with("://") {
                    let ends = |c: char| c.is_whitespace() || "<>\"`".contains(c);
                    i += text[i..].find(ends).unwrap_or(text.len() - i);
                    continue;
                }
                let Some(end) = number(text, i) else {
                    // Of `##5` neither mark begins a reference.
                    i += run(&text[i..], b'#');
                    continue;
                };
                // A part of a path, of a longer name or of an entity, or of a name that was cut.
                let before = text[..start].chars().next_back();
                let part =
                    before.is_some_and(|c| c.is_alphanumeric() || "/\\#&@%=\u{2026}".contains(c));
                let named = b[start..i].iter().any(u8::is_ascii_alphanumeric);
                if !part {
                    out.push(Reference {
                        at: if named { start..end } else { i..end },
                        bare: !named,
                        heading,
                    });
                }
                i = end;
            }
            _ => i += 1,
        }
    }
    out
}

/// Refuse a text with a bare `#n`: the owner cannot tell which repository it is of.
pub fn check(text: &str) -> Result<(), String> {
    let mut all = references(text).into_iter();
    match all.find(|r| r.bare && !r.heading) {
        Some(r) => {
            let bare = &text[r.at];
            Err(format!(
                "{bare} names no repository: write it as REPO{bare}, so that the owner gets a link"
            ))
        }
        None => Ok(()),
    }
}

/// Makes the links of one text. Without an address of the forge each text stays as it is.
pub struct Links<'a> {
    forge: Option<&'a str>,
    /// Seats as they are written, which look like issues: `architect-demo#12`.
    seats: BTreeSet<&'a str>,
}

impl<'a> Links<'a> {
    pub fn new(forge: Option<&'a str>, seats: impl IntoIterator<Item = &'a str>) -> Self {
        Self {
            forge,
            seats: seats.into_iter().collect(),
        }
    }

    /// For the texts of `t`, with the seats that it names.
    pub fn of(forge: Option<&'a str>, t: &'a Thread) -> Self {
        let said = t
            .messages
            .iter()
            .flat_map(|m| [Some(&m.sender), m.fate.taken_by.as_ref()]);
        let decided = t.decisions.iter().map(|d| Some(&d.by));
        let passed = t.proposals.iter();
        let passed = passed.flat_map(|p| [p.to.as_ref(), p.fate.taken_by.as_ref()]);
        let answered = t.answer.iter().map(|a| a.fate.taken_by.as_ref());
        let seats = said.chain(decided).chain(passed).chain(answered).flatten();
        Self::new(forge, seats.chain([&t.seat]).map(String::as_str))
    }

    /// `text` with a link for each `repo#n`.
    pub fn text(&self, text: &str) -> String {
        let Some(forge) = self.forge else {
            return text.to_owned();
        };
        let (mut out, mut done) = (String::with_capacity(text.len()), 0);
        for r in references(text) {
            let name = &text[r.at.clone()];
            let seat = self.seats.contains(name) || WORKERS.iter().any(|w| name.starts_with(w));
            // A bare one is none here either.
            let Some((repo, n)) = parse_issue(name).filter(|_| !seat) else {
                continue;
            };
            out.push_str(&text[done..r.at.start]);
            out.push_str(&format!("[{name}]({forge}/{repo}/issues/{n})"));
            done = r.at.end;
        }
        out.push_str(&text[done..]);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FORGE: Option<&str> = Some("https://forge.example/team");

    fn linked(text: &str) -> String {
        Links::new(FORGE, ["architect-demo#12"]).text(text)
    }

    #[test]
    fn a_reference_becomes_a_link() {
        let link = "[demo#12](https://forge.example/team/demo/issues/12)";
        for (text, want) in [
            ("demo#12", link.to_owned()),
            ("(demo#12).", format!("({link}).")),
            ("# On demo#12", format!("# On {link}")),
            ("**demo#12**, é demo#12", format!("**{link}**, é {link}")),
            ("[demo#12] stays", format!("[{link}] stays")),
            ("`a` demo#12 `b`", format!("`a` {link} `b`")),
            ("a ` alone, demo#12", format!("a ` alone, {link}")),
            ("a ` alone\n\ndemo#12 `", format!("a ` alone\n\n{link} `")),
            ("```\nx\n```\ndemo#12", format!("```\nx\n```\n{link}")),
            (
                "my-repo.rs#3",
                "[my-repo.rs#3](https://forge.example/team/my-repo.rs/issues/3)".into(),
            ),
        ] {
            assert_eq!(linked(text), want);
            // A text that has its links gets no other ones.
            assert_eq!(linked(&want), want);
        }
    }

    #[test]
    fn what_is_no_reference_stays() {
        for text in [
            "",
            "`demo#12`",
            "``a ` demo#12``",
            "```\ndemo#12\n```",
            "~~~ sh\ndemo#12\n```\ndemo#12\n~~~",
            "```\ndemo#12, never closed",
            "[demo#12](https://forge.example/x)",
            "[see [the] demo#12](<https://forge.example/x>)",
            "[demo#12][1]",
            "[demo#12]: https://forge.example/x",
            "https://forge.example/demo#12",
            "<https://forge.example/a?b=demo#12>",
            "other/demo#12",
            "demo\\#12",
            "demo#0 demo#012 demo#12a demo#1.5 demo#",
            "#12",
            // A seat, by its role or since the thread has it.
            "impl-demo#12 review-code-demo#12 architect-demo#12",
            // What a cut has left of a number or of a name.
            "demo#1\u{2026} \u{2026}mo#12",
        ] {
            assert_eq!(linked(text), text);
        }
        let cut = format!("demo#1{CLIPPED}");
        assert_eq!(linked(&cut), cut);
        let long = "[".repeat(1 << 12);
        assert_eq!(linked(&long), long);
    }

    #[test]
    fn without_an_address_nothing_is_changed() {
        let text = "demo#12 and #7";
        assert_eq!(Links::new(None, []).text(text), text);
    }

    #[test]
    fn a_bare_number_is_refused_by_its_name() {
        for text in [
            "#12",
            "Land #12?",
            "(#12)",
            "demo#3, then #12.",
            "a\n- #12",
            "see:#12",
            "# A `b\nc` #12",
            "# A [b\nc](https://forge.example) #12",
        ] {
            let why = check(text).unwrap_err();
            assert!(why.starts_with("#12 names no repository"), "{text}: {why}");
        }
        for text in [
            "demo#12",
            "# 12 options",
            "## After #12",
            "# A `b` [c](https://forge.example) #12\nd",
            "`#12`",
            "```\n#12\n```",
            "https://forge.example/demo/issues/7#12",
            "[#12](https://forge.example/demo/issues/12)",
            "&#39; #fff #0 #1a \\#12",
            "C# 12",
        ] {
            assert_eq!(check(text), Ok(()), "{text}");
        }
    }
}
