//! The lines of a file that `new-copy` counts, its functions and its exception comments.

use std::collections::BTreeSet;

use crate::rust_source::{
    Span, line_comments, mask, matching_delimiter, re, rust_construct_end, string_spans,
    strip_comments,
};

/// Each line that counts, by its number, without the spacing that says nothing.
pub(super) fn counted(raw: &str) -> Vec<(usize, String)> {
    said(raw)
        .lines()
        .enumerate()
        .map(|(at, line)| (at + 1, line.split_ascii_whitespace().collect::<String>()))
        .filter(|(_, line)| !line.chars().all(|c| "(){}[];,?".contains(c)))
        .collect()
}

/// The lines that hold an exception comment with a reason.
pub(super) fn marks(raw: &str) -> BTreeSet<usize> {
    let starts = line_starts(raw);
    line_comments(raw)
        .into_iter()
        .filter(|(_, comment)| re!(r"^//[ \t]*new-copy:[ \t]*exception:[ \t]*\S").is_match(comment))
        .map(|(at, _)| line_at(&starts, at))
        .collect()
}

/// A function, by its first and its last line.
pub(super) struct Function {
    pub(super) name: String,
    pub(super) first: usize,
    pub(super) last: usize,
}

pub(super) fn functions(raw: &str) -> Vec<Function> {
    let (_, code) = strip_comments(raw);
    let starts = line_starts(raw);
    re!(r"\bfn\s+((?:r#)?[A-Za-z_]\w*)")
        .captures_iter(&code)
        .filter_map(|found| {
            let at = found.get(0)?.start();
            let end = rust_construct_end(&code, at)?;
            Some(Function {
                name: found[1].to_owned(),
                first: line_at(&starts, at),
                last: line_at(&starts, end - 1),
            })
        })
        .collect()
}

/// Rust without its comments, `use` lines and attributes. Spaces of a string literal are
/// other characters, so that they stay.
fn said(raw: &str) -> String {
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

fn line_starts(text: &str) -> Vec<usize> {
    let breaks = text.match_indices('\n').map(|(at, _)| at + 1);
    std::iter::once(0).chain(breaks).collect()
}

fn line_at(starts: &[usize], offset: usize) -> usize {
    starts.partition_point(|&start| start <= offset)
}
