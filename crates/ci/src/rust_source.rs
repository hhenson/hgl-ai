//! Source masks retain newlines and byte offsets so all ratchets report the same locations.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::Result;
use regex::Captures;

use crate::common::{git, normalize_join, parent, preceding_line, read};

pub(crate) type Span = (usize, usize);

fn blank(bytes: &mut [u8]) {
    for byte in bytes {
        if *byte != b'\n' {
            *byte = b' ';
        }
    }
}

fn masked_string(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).expect("masks preserve UTF-8 boundaries")
}

pub(crate) fn mask(text: &str, spans: &[Span]) -> String {
    let mut bytes = text.as_bytes().to_vec();
    for &(start, end) in spans {
        blank(&mut bytes[start..end]);
    }
    masked_string(bytes)
}

pub(crate) fn retain_spans(text: &str, mut spans: Vec<Span>) -> String {
    spans.sort_unstable();
    let mut bytes = text.as_bytes().to_vec();
    let mut kept_end = 0;
    for (start, end) in spans {
        if start > kept_end {
            blank(&mut bytes[kept_end..start]);
        }
        kept_end = kept_end.max(end);
    }
    blank(&mut bytes[kept_end..]);
    masked_string(bytes)
}

fn quoted_end(bytes: &[u8], mut i: usize, end: u8) -> usize {
    while let Some(&byte) = bytes.get(i) {
        match byte {
            b'\\' => i += 2,
            byte if byte == end => return i + 1,
            _ => i += 1,
        }
    }
    bytes.len()
}

fn block_end(bytes: &[u8], mut i: usize) -> usize {
    let mut depth = 1;
    while i < bytes.len() && depth != 0 {
        match bytes.get(i..i + 2) {
            Some(b"/*") => {
                depth += 1;
                i += 2;
            }
            Some(b"*/") => {
                depth -= 1;
                i += 2;
            }
            _ => i += 1,
        }
    }
    i
}

// Strings (including byte/raw strings), nested comments, chars, and lifetimes.
/// Each comment and literal as its span and whether it is a comment.
fn comments_and_literals(text: &str) -> Vec<(usize, usize, bool)> {
    let bytes = text.as_bytes();
    let mut found = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let (end, comment) = match bytes[i] {
            b'/' if bytes.get(i + 1) == Some(&b'/') => (
                bytes[i..]
                    .iter()
                    .position(|&c| c == b'\n')
                    .map_or(bytes.len(), |n| i + n),
                true,
            ),
            b'/' if bytes.get(i + 1) == Some(&b'*') => (block_end(bytes, i + 2), true),
            b'"' => (quoted_end(bytes, i + 1, b'"'), false),
            b'\'' => {
                if let Some(character) =
                    re!(r"^'(?:\\(?:u\{[[:xdigit:]_]+\}|x[[:xdigit:]]{2}|[^\n])|[^\\'\n])'")
                        .find(&text[i..])
                {
                    (i + character.end(), false)
                } else {
                    i += 1;
                    continue;
                }
            }
            b'b' | b'c' | b'r'
                if i == 0
                    || !text[..i]
                        .chars()
                        .next_back()
                        .is_some_and(|c| c.is_alphanumeric() || c == '_') =>
            {
                if let Some(raw) = re!(r#"^(?:[bc]?r)(#*)""#).captures(&text[i..]) {
                    let opening = i + raw[0].len();
                    let delimiter = format!("\"{}", &raw[1]);
                    (
                        text[opening..]
                            .find(&delimiter)
                            .map_or(bytes.len(), |n| opening + n + delimiter.len()),
                        false,
                    )
                } else if bytes[i] != b'r' && bytes.get(i + 1) == Some(&b'"') {
                    (quoted_end(bytes, i + 2, b'"'), false)
                } else {
                    i += 1;
                    continue;
                }
            }
            _ => {
                i += 1;
                continue;
            }
        };
        found.push((i, end, comment));
        i = end;
    }
    found
}

pub(crate) fn strip_comments(text: &str) -> (String, String) {
    let mut no_comments = text.as_bytes().to_vec();
    let mut code = no_comments.clone();
    for (start, end, comment) in comments_and_literals(text) {
        blank(&mut code[start..end]);
        if comment {
            blank(&mut no_comments[start..end]);
        }
    }
    (masked_string(no_comments), masked_string(code))
}

/// Each string literal as its offset and the text it denotes.
pub(crate) fn string_literals(text: &str) -> Vec<(usize, String)> {
    comments_and_literals(text)
        .into_iter()
        .filter(|&(_, _, comment)| !comment)
        .filter_map(|(start, end, _)| {
            let literal = &text[start..end];
            let opening = literal.find('"')?;
            let prefix = &literal[..opening];
            // A character literal such as `'"'` has a quote before its `"`.
            if prefix.contains('\'') {
                return None;
            }
            let body = &literal[opening + 1..];
            let hashes = prefix.matches('#').count();
            let body = body
                .get(..body.len().checked_sub(hashes + 1)?)
                .unwrap_or(body);
            Some((
                start,
                if prefix.contains('r') {
                    body.to_owned()
                } else {
                    unescape(body)
                },
            ))
        })
        .collect()
}

fn unescape(body: &str) -> String {
    let mut text = String::with_capacity(body.len());
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            text.push(c);
            continue;
        }
        match chars.next() {
            Some('n' | 'r') => text.push('\n'),
            Some('t') => text.push('\t'),
            // A continued line drops the break and the next line's indentation.
            Some('\n') => while chars.next_if(|c| c.is_whitespace()).is_some() {},
            Some(other @ ('"' | '\'' | '\\')) => text.push(other),
            Some('x') => {
                let hex: String = chars.by_ref().take(2).collect();
                text.push(u8::from_str_radix(&hex, 16).map_or('\0', char::from));
            }
            Some('u') => {
                chars.by_ref().take_while(|&c| c != '}').for_each(drop);
                text.push('\0');
            }
            _ => text.push('\0'),
        }
    }
    text
}

pub(crate) fn matching_delimiter(
    code: &str,
    start: usize,
    opening: u8,
    closing: u8,
) -> Option<usize> {
    let mut depth = 0;
    for (offset, &byte) in code.as_bytes()[start..].iter().enumerate() {
        if byte == opening {
            depth += 1;
        } else if byte == closing {
            depth -= 1;
            if depth == 0 {
                return Some(start + offset);
            }
        }
    }
    None
}

pub(crate) fn skip_space(text: &str, start: usize) -> usize {
    start + text[start..].len() - text[start..].trim_start().len()
}

pub(crate) fn split_predicates(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut depth = 0;
    for (i, byte) in text.bytes().enumerate() {
        match byte {
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth -= 1,
            b',' if depth == 0 => {
                parts.push(&text[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    // A trailing comma adds no predicate.
    if !text[start..].trim().is_empty() {
        parts.push(&text[start..]);
    }
    parts
}

pub(crate) fn predicate_args<'a>(expression: &'a str, call: &Captures<'_>) -> Option<&'a str> {
    let start = call.get(0)?.end();
    let end = matching_delimiter(expression, start - 1, b'(', b')')?;
    (end + 1 == expression.len()).then(|| &expression[start..end])
}

fn test_only_cfg(expression: &str) -> bool {
    let expression = expression.trim();
    if expression == "test" {
        return true;
    }
    re!(r"^all\s*\(")
        .captures(expression)
        .and_then(|call| predicate_args(expression, &call))
        .is_some_and(|args| split_predicates(args).into_iter().any(test_only_cfg))
}

pub(crate) fn rust_construct_end(code: &str, start: usize) -> Option<usize> {
    let bytes = code.as_bytes();
    let (mut paren, mut bracket, mut angle) = (0, 0, 0);
    let (mut where_clause, mut generics_allowed) = (false, false);
    let mut i = start;
    while i < bytes.len() {
        let byte = bytes[i];
        let outer = paren == 0 && bracket == 0;
        match byte {
            b';' if outer => return Some(i + 1),
            b'}' if outer => return Some(i),
            b'(' => paren += 1,
            b')' if paren == 0 => return Some(i),
            b')' => paren -= 1,
            b'[' => bracket += 1,
            b']' if bracket == 0 => return Some(i),
            b']' => bracket -= 1,
            b'<' if outer && generics_allowed => angle += 1,
            b'>' if outer
                && angle > 0
                && !matches!(bytes.get(i.wrapping_sub(1)), Some(b'-' | b'=')) =>
            {
                angle -= 1
            }
            b'{' if outer && angle == 0 => {
                let end = skip_space(code, matching_delimiter(code, i, b'{', b'}')? + 1);
                if re!(r"^else\b").is_match(&code[end..]) {
                    i = end + 4;
                    continue;
                }
                return Some(end + usize::from(matches!(bytes.get(end), Some(b';' | b','))));
            }
            b',' if outer && angle == 0 && !where_clause => return Some(i + 1),
            b'f' | b's' | b'e' | b't' | b'i' | b'w' if outer => {
                let word_boundary = code[..i]
                    .chars()
                    .next_back()
                    .is_none_or(|c| !c.is_alphanumeric() && c != '_');
                if word_boundary {
                    generics_allowed |=
                        re!(r"^(?:fn|struct|enum|trait|type|impl)\b").is_match(&code[i..]);
                    where_clause |= angle == 0 && re!(r"^where\b").is_match(&code[i..]);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// The predicate inside `cfg(...)`, without the trailing comma Rust allows.
pub(crate) fn cfg_predicate(inside: &str) -> &str {
    let inside = inside.trim_end();
    inside.strip_suffix(',').unwrap_or(inside)
}

pub(crate) fn cfg_spans(code: &str, keep: impl Fn(&str) -> bool) -> Vec<Span> {
    cfg_spans_in(code, code, keep)
}

/// Finds attributes and their items in `code` and reads each predicate from `text`,
/// which has the same offsets.
pub(crate) fn cfg_spans_in(code: &str, text: &str, keep: impl Fn(&str) -> bool) -> Vec<Span> {
    re!(r"(?m)^[ \t]*#\s*\[\s*cfg\s*\(")
        .find_iter(code)
        .filter_map(|attr| {
            let opening = attr.end() - 1;
            let closing = matching_delimiter(code, opening, b'(', b')')?;
            if !keep(cfg_predicate(&text[opening + 1..closing])) {
                return None;
            }
            let bracket = attr.start() + attr.as_str().find('[')?;
            let end = matching_delimiter(code, bracket, b'[', b']')? + 1;
            // From the `#`: blanked text before it may close a comment in the source.
            let hash = attr.start() + attr.as_str().find('#')?;
            Some((hash, rust_construct_end(code, end)?))
        })
        .collect()
}

pub(crate) fn mask_rust_tests(text: &str) -> String {
    let (_, code) = strip_comments(text);
    mask(text, &cfg_spans(&code, test_only_cfg))
}

pub(crate) fn crate_of(path: &str) -> Option<&str> {
    let mut parts = path.splitn(4, '/');
    (parts.next()? == "crates").then_some(())?;
    let name = parts.next()?;
    (parts.next()? == "src").then_some(())?;
    Some(&path[..("crates//src".len() + name.len())])
}

pub(crate) fn module_dir(path: &str) -> &str {
    let (directory, name) = path.rsplit_once('/').unwrap_or(("", path));
    if matches!(name, "lib.rs" | "main.rs" | "mod.rs") || directory.ends_with("/bin") {
        directory
    } else {
        path.strip_suffix(".rs").unwrap_or(path)
    }
}

pub(crate) fn module_decls(text: &str) -> impl Iterator<Item = Captures<'_>> {
    re!(r"(?m)^[ \t]*(?:pub(?:\s*\([^)]*\))?\s+)?mod\s+([A-Za-z_]\w*)\s*;").captures_iter(text)
}

pub(crate) fn path_attr(line: &str) -> Option<&str> {
    re!(r#"#\s*\[\s*path\s*=\s*"([^"]+)"\s*\]\s*$"#)
        .captures(line)
        .and_then(|attr| attr.get(1))
        .map(|path| path.as_str())
}

pub(crate) struct Source {
    pub(crate) no_comments: String,
    pub(crate) code: String,
}

pub(crate) fn production_files(
    root: &Path,
    files: &BTreeSet<String>,
    revision: Option<&str>,
) -> Result<BTreeMap<String, Source>> {
    let path_root = re!(r"^crates/[^/]+/src/(?:lib|main|bin/[^/]+)\.rs$");
    let pending: Vec<_> = files
        .iter()
        .filter(|path| path_root.is_match(path))
        .cloned()
        .collect();
    production_files_from(root, files, revision, pending)
}

pub(crate) fn production_files_from(
    root: &Path,
    files: &BTreeSet<String>,
    revision: Option<&str>,
    mut pending: Vec<String>,
) -> Result<BTreeMap<String, Source>> {
    let roots: BTreeSet<_> = pending.iter().cloned().collect();
    let mut reached = BTreeMap::new();
    while let Some(path) = pending.pop() {
        if reached.contains_key(&path) || !files.contains(&path) {
            continue;
        }
        let data = match revision {
            Some(revision) => git(root, &["show", &format!("{revision}:{path}")])?,
            None => read(root, &path)?,
        };
        let (no_comments, code) = strip_comments(&mask_rust_tests(&data));
        for declaration in module_decls(&code) {
            let offset = declaration.get(0).unwrap().start();
            let name = &declaration[1];
            let line_start = no_comments[..offset].rfind('\n').map_or(0, |at| at + 1);
            let attrs = no_comments[..line_start]
                .trim_end()
                .lines()
                .rev()
                .take_while(|line| line.trim().starts_with("#["));
            if attrs.into_iter().any(|line| re!(r#"#\s*\[\s*cfg\s*\(\s*any\s*\(\s*test\s*,\s*feature\s*=\s*"test-util"\s*\)\s*\)\s*\]"#).is_match(line)) {
                continue;
            }
            if let Some(target) = path_attr(preceding_line(&no_comments, offset)) {
                pending.push(normalize_join(parent(&path), target));
            } else {
                let base = if roots.contains(&path) {
                    parent(&path)
                } else {
                    module_dir(&path)
                };
                pending.extend([
                    normalize_join(base, &format!("{name}.rs")),
                    normalize_join(base, &format!("{name}/mod.rs")),
                ]);
            }
        }
        reached.insert(path, Source { no_comments, code });
    }
    Ok(reached)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_nested_comments_raw_literals_and_chars_at_the_same_byte_offsets() {
        let source = r###"// comment "... é
/* outside /* nested */ tail */
fn sample<'a>(x: &'a str) {
    let _ = br#"💡 // not a comment }"#;
    let _ = '\u{00a9}';
    let _ = x;
}
"###;
        let (no_comments, code) = strip_comments(source);
        assert_eq!(source.len(), no_comments.len());
        assert_eq!(source.len(), code.len());
        assert!(no_comments.contains("// not a comment }"));
        assert!(!no_comments.contains("outside"));
        assert!(!code.contains("not a comment"));
        assert!(!code.contains("00a9"));
        assert!(code.contains("fn sample<'a>(x: &'a str)"));
        assert_eq!(source.find("let _ = x"), code.find("let _ = x"));
    }

    #[test]
    fn preserves_items_after_nested_test_only_generics_and_where_clauses() {
        let source = r###"
#[cfg(all(unix, test))]
fn only_test<const P: usize>() -> impl Iterator<Item = [u8; P]>
where [u8; P]: Copy,
{
    [r#"[(})]"#].iter().map(|_| [0; P])
}
fn production() {}
mod inner {
    #[cfg(test)]
    type Callback = for<'a> fn(&'a (u8, u8)) -> Result<(), ()>;
    fn production_in_module() {}
}
"###;
        let masked = mask_rust_tests(source);
        for removed in ["fn only_test", "type Callback", "[0; P]"] {
            assert!(!masked.contains(removed));
        }
        for kept in ["fn production()", "mod inner", "fn production_in_module()"] {
            assert_eq!(source.find(kept), masked.find(kept));
        }
    }

    #[test]
    fn preserves_production_after_test_only_expression_arms_and_else_blocks() {
        let source = r#"
fn run() {
    let result = match input {
        #[cfg(test)]
        Only::Test => if ready { test_value() } else { other_test_value() },
        _ => production_value(),
    };
    consume(result);
}
"#;
        let masked = mask_rust_tests(source);
        assert!(!masked.contains("test_value"));
        assert_eq!(
            source.find("production_value"),
            masked.find("production_value")
        );
        assert_eq!(
            source.find("consume(result)"),
            masked.find("consume(result)")
        );
    }
}
