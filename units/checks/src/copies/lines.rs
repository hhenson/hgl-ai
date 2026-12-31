//! The lines of a file that `new-copy` counts, its functions and its exception comments.

use std::collections::BTreeSet;

use crate::rust_source::{
    Span, line_comments, mask, matching_delimiter, re, rust_construct_end, string_spans,
    strip_comments,
};

/// What a file is written in: Rust, or a language that is read line by line.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Language {
    Rust,
    Shell,
    Script,
}

impl Language {
    pub(super) fn of(path: &str) -> Option<Self> {
        match path.rsplit_once('.')?.1 {
            "rs" => Some(Self::Rust),
            "sh" => Some(Self::Shell),
            "js" => Some(Self::Script),
            _ => None,
        }
    }

    fn comment(self, line: &str) -> bool {
        match self {
            Self::Shell => line.starts_with('#'),
            _ => ["//", "/*", "*/", "* "].iter().any(|c| line.starts_with(c)) || line == "*",
        }
    }

    /// Each line that counts, by its number, without the spacing that says nothing.
    pub(super) fn counted(self, raw: &str) -> Vec<(usize, String)> {
        let lone = |line: &str| {
            line.chars().all(|c| "(){}[];,?".contains(c))
                || self == Self::Shell && matches!(line, "fi" | "done" | "esac")
        };
        let text = match self {
            Self::Rust => rust(raw),
            _ => raw.to_owned(),
        };
        text.lines()
            .enumerate()
            .map(|(at, line)| (at + 1, line.trim_ascii()))
            .filter(|(_, line)| {
                self == Self::Rust
                    || !self.comment(line) && !(self == Self::Script && line.starts_with("import "))
            })
            .map(|(at, line)| match self {
                Self::Rust => (at, line.split_ascii_whitespace().collect()),
                _ => (at, line.to_owned()),
            })
            .filter(|(_, line): &(_, String)| !lone(line))
            .collect()
    }

    /// The lines that hold an exception comment with a reason.
    pub(super) fn marks(self, raw: &str) -> BTreeSet<usize> {
        let mark = re!(r"^(?://|#)[ \t]*new-copy:[ \t]*exception:[ \t]*\S");
        if self == Self::Rust {
            let starts = line_starts(raw);
            return line_comments(raw)
                .into_iter()
                .filter(|(_, comment)| mark.is_match(comment))
                .map(|(at, _)| line_at(&starts, at))
                .collect();
        }
        raw.lines()
            .enumerate()
            .map(|(at, line)| (at + 1, line.trim_ascii()))
            .filter(|(_, line)| self.comment(line) && mark.is_match(line))
            .map(|(at, _)| at)
            .collect()
    }

    pub(super) fn functions(self, raw: &str) -> Vec<Function> {
        let code = match self {
            Self::Rust => strip_comments(raw).1,
            _ => raw.to_owned(),
        };
        let starts = line_starts(raw);
        let name = match self {
            Self::Rust => re!(r"\bfn\s+((?:r#)?[A-Za-z_]\w*)"),
            Self::Shell => re!(r"(?m)^[ \t]*([A-Za-z_]\w*)[ \t]*\(\)"),
            Self::Script => re!(r"(?m)^[ \t]*(?:export\s+)?(?:async\s+)?function\s+(\w+)"),
        };
        name.captures_iter(&code)
            .filter_map(|found| {
                let at = found.get(0)?.start();
                let first = line_at(&starts, at);
                let last = match self {
                    Self::Rust => line_at(&starts, rust_construct_end(&code, at)? - 1),
                    _ => closing(raw, first)?,
                };
                Some(Function {
                    name: found[1].to_owned(),
                    first,
                    last,
                })
            })
            .collect()
    }
}

/// Rust without its comments, `use` lines and attributes. Spaces of a string literal are
/// other characters, so that they stay.
fn rust(raw: &str) -> String {
    let (text, code) = strip_comments(raw);
    let mut left_out: Vec<Span> = re!(r"(?m)^[ \t]*(?:pub(?:\s*\([^)]*\))?\s+)?use\s[^;]*;")
        .find_iter(&code)
        .map(|found| (found.start(), found.end()))
        .collect();
    left_out.extend(re!(r"#\s*!?\s*\[").find_iter(&code).filter_map(|found| {
        let end = matching_delimiter(&code, found.end() - 1, b'[', b']')?;
        Some((found.start(), end + 1))
    }));
    let mut bytes = text.as_bytes().to_vec();
    for ((start, end), _, is_raw) in string_spans(raw) {
        // The spaces that begin the line after a `\` are no part of the text.
        let (mut escaped, mut continued) = (false, false);
        for byte in &mut bytes[start..end] {
            let space = byte.is_ascii_whitespace();
            continued = continued && space || !is_raw && escaped && *byte == b'\n';
            escaped = *byte == b'\\' && !escaped || escaped && *byte == b'\r';
            if !continued {
                match *byte {
                    b' ' => *byte = 1,
                    b'\t' => *byte = 2,
                    _ => {}
                }
            }
        }
    }
    mask(
        &String::from_utf8(bytes).expect("one ASCII byte for another"),
        &left_out,
    )
}

/// A function, by its first and its last line.
pub(super) struct Function {
    pub(super) name: String,
    pub(super) first: usize,
    pub(super) last: usize,
}

/// The line of the brace that ends a block of a script: the next as far in as line `first`.
fn closing(raw: &str, first: usize) -> Option<usize> {
    let mut lines = raw.lines().enumerate().skip(first - 1);
    let (_, line) = lines.next()?;
    let indent = &line[..line.len() - line.trim_ascii_start().len()];
    if line.trim_ascii_end().ends_with('}') {
        return Some(first);
    }
    lines
        .find(|(_, line)| {
            line.strip_prefix(indent)
                .is_some_and(|rest| rest.starts_with('}'))
        })
        .map(|(at, _)| at + 1)
}

fn line_starts(text: &str) -> Vec<usize> {
    let breaks = text.match_indices('\n').map(|(at, _)| at + 1);
    std::iter::once(0).chain(breaks).collect()
}

fn line_at(starts: &[usize], offset: usize) -> usize {
    starts.partition_point(|&start| start <= offset)
}
