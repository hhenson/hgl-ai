//! Redaction for diagnostics and model evidence.

use regex::Regex;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::LazyLock;

/// One sensitive shape each, but for the named fields of [`fields`]. Home paths are last.
/// An escaped line end can stand right before one, where `\b` alone sees no word start.
const SHAPES: [&str; 6] = [
    r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|\z)",
    r"(?:\\[nrt]|\b)(?:github_pat_|sk-(?:proj-|ant-)?|AIza)[A-Za-z0-9_-]{12,}",
    r"(?:\\[nrt]|\b)gh[pousr]_[A-Za-z0-9_-](?:[A-Za-z0-9_-]|\.[A-Za-z0-9_-]){11,}",
    r"(?:\\[nrt]|\b)(?:(?:AKIA|ASIA)[A-Z0-9]{16}|S[UAON][A-Z2-7]{54,56})\b",
    r"(?:\\[nrt]|\b)(?:https?|nats|tls)://[^\s/:@]+:[^\s/@]+@",
    r#"(?:/(?:home|Users)/|[A-Z]:\\Users\\)[^\s"'<>]+"#,
];

static SENSITIVE: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    let shape = |s: &&str| Regex::new(&format!("(?is){s}")).expect("sensitive pattern");
    SHAPES.iter().map(shape).collect()
});

/// The name of a field with a secret value, up to where the value starts, or the scheme of
/// a credential without a name. A name may have a prefix, as an environment variable has.
/// `seed` takes none: a failing test's `random_seed=42` is evidence.
static NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)(?:\\[nrt]|\b)(?:(?:Bearer|Basic)[ \t]+",
        r"|(?:(?:[A-Za-z0-9_-]*[_-])?(?:password|passwd|api[_-]?key|(?:access[_-]?)?token",
        r"|secret(?:[_-]access[_-]key)?|authorization)|seed)",
        r#"\\*["']?[ \t]*[:=]{1,2}>?[ \t]*)"#,
    ))
    .expect("name pattern")
});

/// The scheme after a name, which is not yet the value.
static SCHEME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:(?:Bearer|Basic|Digest|Negotiate|token)[ \t]+)+").expect("scheme pattern")
});

/// Whether a quote, escaped or not, is at `at`.
fn is_quote(s: &str, at: usize) -> bool {
    s[at..].trim_start_matches('\\').starts_with(['"', '\''])
}

/// The end of the quoted text that opens at `at`, if it closes on its line. A quote with
/// more backslashes than the opening one is part of the text.
fn closed(s: &str, at: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let level = bytes[at..].iter().take_while(|b| **b == b'\\').count();
    let quote = bytes[at + level];
    let mut from = at + level + 1;
    if bytes[from..].starts_with(&[quote, quote]) {
        from += 2;
    }
    let mut slashes = 0;
    for (i, b) in bytes.iter().enumerate().skip(from) {
        match *b {
            b'\r' | b'\n' => return None,
            b'\\' => slashes += 1,
            b if b == quote
                && (slashes <= level || (slashes - level).is_multiple_of(2 * (level + 1))) =>
            {
                return Some(i + 1);
            }
            _ => slashes = 0,
        }
    }
    None
}

/// Whether a quote that ends at `at` ends the value too: what follows is no part of a word.
fn value_ends(s: &str, at: usize) -> bool {
    let next = s[at..].chars().next();
    next.is_none_or(|c| c.is_whitespace() || r#",;:.)]}>"'`\=/&|"#.contains(c))
}

/// The byte ranges of the named fields in `s`, each from its name to the end of its value.
/// A value ends at its closing quote, or at white space, a comma, a semicolon or a closing
/// bracket outside quotes; a bracket inside a word does not end it, nor does a quote. A
/// quote that stays open ends with its line. Each name is found on its own, so no value
/// can take the name of the field after it (hgl-ai#3506).
fn fields(s: &str) -> Vec<Range<usize>> {
    // Names can share a value's end. Both keep the search linear in the text: the last
    // stretch without a quote, and where the value ends after each quote inside a word.
    let mut plain = 0..0;
    let mut word_end = 0;
    let mut quotes: HashMap<usize, usize> = HashMap::new();
    let mut found = Vec::new();
    for name in NAME.find_iter(s) {
        let scheme = SCHEME.find(&s[name.end()..]).map_or(0, |m| m.end());
        let from = name.end() + scheme;
        let mut at = from;
        let mut passed = Vec::new();
        let mut opens = is_quote(s, from);
        let mut end = loop {
            if opens {
                match closed(s, at) {
                    Some(end) if value_ends(s, end) => break end,
                    Some(end) => at = end,
                    None if at == from => {
                        break s[at..].find(['\r', '\n']).map_or(s.len(), |n| at + n);
                    }
                    // An apostrophe.
                    None => at += s[at..].find(['"', '\'']).map_or(0, |n| n + 1),
                }
            }
            if !plain.contains(&at) {
                let stop = |c: char| c.is_whitespace() || ",;\"'".contains(c);
                let mut stop = s[at..].find(stop).map_or(s.len(), |n| at + n);
                if s[stop..].starts_with(['"', '\'']) {
                    stop = at + s[at..stop].trim_end_matches('\\').len();
                }
                plain = at..stop;
                word_end = at + s[at..stop].trim_end_matches([')', ']', '}']).len();
            }
            let stop = plain.end;
            opens = is_quote(s, stop) && {
                let quote = s[stop..].find(['"', '\'']).map_or(stop, |n| stop + n + 1);
                !value_ends(s, quote)
            };
            if !opens {
                break if word_end > at { word_end } else { stop };
            }
            if let Some(end) = quotes.get(&stop) {
                break *end;
            }
            passed.push(stop);
            at = stop;
        };
        quotes.extend(passed.into_iter().map(|quote| (quote, end)));
        let pair = |(open, close)| s[from..].starts_with(open) && s[end..].starts_with(close);
        if [('(', ')'), ('[', ']'), ('{', '}')].into_iter().any(pair) {
            end += 1;
        }
        // A scheme with no name is a common word: a short word after it stays.
        let least = if name.as_str().contains([':', '=']) {
            1
        } else {
            12
        };
        if end - name.end() >= least {
            found.push(name.start()..end);
        }
    }
    found
}

/// The byte ranges of `SHAPES` and of the named fields in `s`, in order. Each is looked for
/// in the whole text and ranges that overlap become one, so a field that ends inside a
/// longer secret does not leave the rest of it readable (hgl-ai#3460).
fn spans(s: &str) -> Vec<Range<usize>> {
    let found = SENSITIVE.iter().flat_map(|shape| shape.find_iter(s));
    let mut found: Vec<_> = found.map(|m| m.range()).chain(fields(s)).collect();
    for m in &mut found {
        // The escaped line end before a shape stays.
        m.start += if s[m.start..].starts_with('\\') { 2 } else { 0 };
    }
    found.sort_unstable_by_key(|m| m.start);
    let mut spans: Vec<Range<usize>> = Vec::with_capacity(found.len());
    for m in found {
        match spans.last_mut() {
            Some(last) if m.start < last.end => last.end = last.end.max(m.end),
            _ => spans.push(m),
        }
    }
    spans
}

/// Mask known credential shapes and local home paths.
pub fn redact(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut at = 0;
    for span in spans(s) {
        out.push_str(&s[at..span.start]);
        out.push_str("[redacted]");
        at = span.end;
    }
    out.push_str(&s[at..]);
    out
}

/// Characters a rendered line shows only escaped: Unicode other (control,
/// format, surrogate, private, unassigned), marks and separators but the space.
/// The regex crate's tables are pinned by `Cargo.lock`, so the set does not
/// change with the toolchain as `str::escape_debug`'s does (hgl-ai#376).
const UNPLAIN: &str = r"\p{C}\p{M}\p{Z}";

static ESCAPED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r#"[{UNPLAIN}\\'"&&[^ ]]"#)).expect("escaped class"));

/// Escape `s` for one line: quote backslashes and quotes, and write each
/// character is_plain rejects as `\t`, `\r`, `\n`, `\0` or `\u{hex}`.
pub fn escape(s: &str) -> String {
    ESCAPED_RE
        .replace_all(s, |m: &regex::Captures<'_>| {
            m[0].chars()
                .map(|c| match c {
                    '\\' | '\'' | '"' => format!("\\{c}"),
                    '\t' => r"\t".to_owned(),
                    '\r' => r"\r".to_owned(),
                    '\n' => r"\n".to_owned(),
                    '\0' => r"\0".to_owned(),
                    c => format!("\\u{{{:x}}}", c as u32),
                })
                .collect::<String>()
        })
        .into_owned()
}

/// Mask sensitive text and escape control characters.
pub fn line(s: &str) -> String {
    escape(&redact(s))
}

static HIDDEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{C}\u{2028}\u{2029}&&[^\t]]").expect("hidden class"));

/// Quote untrusted text for a note. Keep its lines and code readable, mask
/// sensitive text and hidden characters, and bound the source bytes shown.
pub fn quoted(s: &str, max_bytes: usize) -> String {
    let safe = redact(s);
    let mut end = safe.len().min(max_bytes);
    while !safe.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::new();
    for line in safe[..end].trim_end().lines() {
        out.push_str("> ");
        out.push_str(&HIDDEN.replace_all(line, "\u{fffd}"));
        out.push('\n');
    }
    if end < safe.len() {
        out.push_str("> … (cut here; the receipt has the rest)\n");
    }
    out
}

/// Mask sensitive text, escape control characters and bound the rendered bytes.
pub fn single_line(s: &str, max_bytes: usize) -> String {
    bound(line(s), max_bytes)
}

/// Bound the bytes of a rendered [`line`].
pub fn bound(mut escaped: String, max_bytes: usize) -> String {
    if escaped.len() > max_bytes {
        let suffix = if max_bytes >= 3 { "…" } else { "" };
        let mut end = max_bytes - suffix.len();
        while !escaped.is_char_boundary(end) {
            end -= 1;
        }
        escaped.truncate(end);
        escaped.push_str(suffix);
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The case list of hgl-ai#2982, hgl-ai#3460 and hgl-ai#3506. The units that mask keep
    /// this file the same.
    fn cases() -> serde_json::Value {
        serde_json::from_str(include_str!("../tests/fixtures/redaction.json")).unwrap()
    }

    #[test]
    fn the_shared_cases_are_masked() {
        let text = |case: &serde_json::Value, key: &str| case[key].as_str().unwrap().to_owned();
        for case in cases()["inline"].as_array().unwrap() {
            let (raw, masked) = (text(case, "text"), text(case, "masked"));
            assert_eq!(redact(&raw), masked, "{raw}");
            let line = redact(&format!("env: A=1 {raw}\nB=2, end"));
            assert_eq!(line, format!("env: A=1 {masked}\nB=2, end"));
        }
        for case in cases()["whole"].as_array().unwrap() {
            assert_eq!(redact(&text(case, "text")), text(case, "masked"));
        }
    }

    /// Every form of a secret beside every other one, with each text between them
    /// (hgl-ai#3506).
    #[test]
    fn no_field_shows_the_secret_of_its_neighbour() {
        let cases = cases();
        let rows = |key: &str| cases[key].as_array().unwrap();
        let text = |row: &serde_json::Value| row["text"].as_str().unwrap().to_owned();
        for (first, second) in rows("fields")
            .iter()
            .flat_map(|first| rows("fields").iter().map(move |second| (first, second)))
        {
            for between in rows("between") {
                let between = between.as_str().unwrap();
                let log = format!("A=1 {}{between}{}\nB=2, end", text(first), text(second));
                let masked = redact(&log);
                assert!(masked.starts_with("A=1 "), "{log}");
                assert!(masked.ends_with("\nB=2, end"), "{log}");
                let masks = spans(&log);
                for secret in [first, second]
                    .iter()
                    .flat_map(|row| row["secret"].as_array().unwrap())
                {
                    let secret = secret.as_str().unwrap();
                    assert!(!masked.contains(secret), "{log}\n{masked}");
                    for (at, _) in log.match_indices(secret) {
                        let end = at + secret.len();
                        let whole = masks.iter().any(|m| m.start <= at && end <= m.end);
                        assert!(whole, "{log}\n{masked}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_long_line_of_names_is_searched_once() {
        // A search from each name to the end of the line would not end in a test's time.
        for part in ["token=", "token=\"", "token=a'b\"", "token=\\\"x"] {
            let line = format!("{}{}", part.repeat(200_000), ")".repeat(200_000));
            assert!(!redact(&line).contains("token"), "{part}");
        }
    }

    #[test]
    fn quoted_text_keeps_its_lines_hides_controls_and_stops_at_its_bound() {
        let shown = quoted("a\n\t`b`\u{202e}\u{7}c\n\n", 100);
        assert_eq!(shown, "> a\n> \t`b`\u{fffd}\u{fffd}c\n");
        let cut = quoted("éé\nsecond", 3);
        assert_eq!(cut, "> é\n> … (cut here; the receipt has the rest)\n");
    }
}
