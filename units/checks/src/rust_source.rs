//! Masking Rust code, for the literals and `test-sleeps` rules. v2's
//! `crates/ci/src/rust_source.rs`: `mask_rust_tests`, `strip_comments`, `cfg_spans`,
//! `mask`, `retain_spans` and `string_literals`, moved with what they call. Masks retain
//! newlines and byte offsets, so a finding keeps its line. Not carried: the module walk
//! (`production_files`; `test_code.rs` has what it needs of it) and `crate_of`, which v2's
//! other ratchets use.

use regex::Captures;

macro_rules! re {
    ($pattern:literal) => {{
        static REGEX: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| regex::Regex::new($pattern).unwrap());
        &*REGEX
    }};
}
pub(crate) use re;

pub type Span = (usize, usize);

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

pub fn mask(text: &str, spans: &[Span]) -> String {
    let mut bytes = text.as_bytes().to_vec();
    for &(start, end) in spans {
        blank(&mut bytes[start..end]);
    }
    masked_string(bytes)
}

pub fn retain_spans(text: &str, mut spans: Vec<Span>) -> String {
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
                if let Some(identifier) =
                    re!(r"^r#(?:_|\p{XID_Start})\p{XID_Continue}*").find(&text[i..])
                {
                    i += identifier.end();
                    continue;
                }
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

pub fn strip_comments(text: &str) -> (String, String) {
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

/// Each line comment (`//...`) as its byte offset and full text, excluding block comments
/// and string literals.
pub fn line_comments(text: &str) -> Vec<(usize, &str)> {
    comments_and_literals(text)
        .into_iter()
        .filter(|&(start, _, comment)| comment && text.as_bytes()[start..].starts_with(b"//"))
        .map(|(start, end, _)| (start, &text[start..end]))
        .collect()
}

/// Each string literal as its offset and the text it denotes.
pub fn string_literals(text: &str) -> Vec<(usize, String)> {
    string_spans(text)
        .map(|((start, _), body, raw)| {
            (
                start,
                if raw {
                    body.to_owned()
                } else {
                    unescape(body, |_, _| {})
                },
            )
        })
        .collect()
}

pub(crate) fn string_spans(text: &str) -> impl Iterator<Item = (Span, &str, bool)> {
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
            Some(((start, end), body, prefix.contains('r')))
        })
}

pub(crate) fn unescape(body: &str, mut new_line: impl FnMut(usize, usize)) -> String {
    let mut text = String::with_capacity(body.len());
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            text.push(c);
            if c == '\n' {
                new_line(text.len(), 1);
            }
            continue;
        }
        match chars.next() {
            Some('n') => text.push('\n'),
            Some('r') => text.push('\r'),
            Some('t') => text.push('\t'),
            // A continued line drops the break and the next line's indentation.
            Some(c) if c == '\n' || (c == '\r' && chars.next_if_eq(&'\n').is_some()) => {
                let mut lines = 1;
                while let Some(space) = chars.next_if(|&c| matches!(c, ' ' | '\t' | '\r' | '\n')) {
                    lines += usize::from(space == '\n');
                }
                new_line(text.len(), lines);
            }
            Some(other @ ('"' | '\'' | '\\')) => text.push(other),
            Some('x') => {
                let hex: String = chars.by_ref().take(2).collect();
                text.push(u8::from_str_radix(&hex, 16).map_or('\0', char::from));
            }
            Some('u') if chars.peek() == Some(&'{') => {
                chars.next();
                let hex: String = chars
                    .by_ref()
                    .take_while(|&c| c != '}')
                    .filter(|&c| c != '_')
                    .collect();
                let ch = u32::from_str_radix(&hex, 16)
                    .ok()
                    .and_then(char::from_u32)
                    .unwrap_or('\0');
                text.push(ch);
            }
            _ => text.push('\0'),
        }
    }
    text
}

pub fn matching_delimiter(code: &str, start: usize, opening: u8, closing: u8) -> Option<usize> {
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

pub fn skip_space(text: &str, start: usize) -> usize {
    start + text[start..].len() - text[start..].trim_start().len()
}

pub fn split_predicates(text: &str) -> Vec<&str> {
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

pub fn predicate_args<'a>(expression: &'a str, call: &Captures<'_>) -> Option<&'a str> {
    let start = call.get(0)?.end();
    let end = matching_delimiter(expression, start - 1, b'(', b')')?;
    (end + 1 == expression.len()).then(|| &expression[start..end])
}

pub(crate) fn test_only_cfg(expression: &str) -> bool {
    let expression = expression.trim();
    if expression == "test" {
        return true;
    }
    re!(r"^all\s*\(")
        .captures(expression)
        .and_then(|call| predicate_args(expression, &call))
        .is_some_and(|args| split_predicates(args).into_iter().any(test_only_cfg))
}

pub fn rust_construct_end(code: &str, start: usize) -> Option<usize> {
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
pub fn cfg_predicate(inside: &str) -> &str {
    let inside = inside.trim_end();
    inside.strip_suffix(',').unwrap_or(inside)
}

pub fn cfg_spans(code: &str, keep: impl Fn(&str) -> bool) -> Vec<Span> {
    cfg_spans_in(code, code, keep)
}

/// Finds attributes and their items in `code` and reads each predicate from `text`,
/// which has the same offsets.
pub fn cfg_spans_in(code: &str, text: &str, keep: impl Fn(&str) -> bool) -> Vec<Span> {
    re!(r"#\s*\[\s*cfg\s*\(")
        .find_iter(code)
        .filter_map(|attr| {
            let opening = attr.end() - 1;
            let closing = matching_delimiter(code, opening, b'(', b')')?;
            if !keep(cfg_predicate(&text[opening + 1..closing])) {
                return None;
            }
            let bracket = attr.start() + attr.as_str().find('[')?;
            let end = matching_delimiter(code, bracket, b'[', b']')? + 1;
            Some((attr.start(), rust_construct_end(code, end)?))
        })
        .collect()
}

pub fn mask_rust_tests(text: &str) -> String {
    let (_, code) = strip_comments(text);
    mask(text, &cfg_spans(&code, test_only_cfg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_nested_comments_raw_literals_and_chars_at_the_same_byte_offsets() {
        let source = r###"// comment "... é
/* outside /* nested */ tail */
const RAW: &str = r#"interior " quote"#;
tokens!(r#r"\"");
// retained comment
fn sample<'a>(x: &'a str) {
    let _ = br#"💡 // not a comment }"#;
    let _ = '\u{00a9}';
    let _ = x;
}
"###;
        let (no_comments, code) = strip_comments(source);
        let invocation = source.find(r#""\"""#).unwrap();
        assert_eq!(source.find("fn sample"), code.find("fn sample"));
        assert_eq!(
            line_comments(source),
            [
                (0, "// comment \"... é"),
                (
                    source.find("// retained comment").unwrap(),
                    "// retained comment"
                ),
            ],
        );
        let strings = string_literals(source);
        assert_eq!(strings[0].1, "interior \" quote");
        assert_eq!(strings[1], (invocation, "\"".to_owned()));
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

    #[test]
    fn finds_same_line_cfg_attributes_and_only_line_comments() {
        let source = r#"
#[cfg(test)] #[cfg(feature = "integration")] mod live { fn f() {} }
/* // not a line comment */
let _ = "// also not a line comment";
// real line comment
"#;
        let (text, code) = strip_comments(source);
        let spans = cfg_spans_in(&code, &text, |p| p.contains("integration"));
        assert_eq!(spans.len(), 1);
        assert!(source[spans[0].0..spans[0].1].starts_with("#[cfg(feature = \"integration\")]"));
        let found = line_comments(source);
        let comments: Vec<&str> = found.iter().map(|&(_, s)| s).collect();
        assert_eq!(comments, ["// real line comment"]);
    }

    #[test]
    fn decodes_unicode_escapes_in_string_literals() {
        let source = r#"let p = "../../c\u{61}p/\u{00_75}nit.toml";"#;
        let lits = string_literals(source);
        assert_eq!(lits.len(), 1);
        assert_eq!(lits[0].1, "../../cap/unit.toml");
    }
}
