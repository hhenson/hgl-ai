//! Redaction for diagnostics and model evidence.

use regex::Regex;
use std::ops::Range;
use std::sync::LazyLock;

/// One sensitive shape each: credentials, then home paths.
const SHAPES: [&str; 8] = [
    r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|\z)",
    r"\b(?:github_pat_|sk-(?:proj-|ant-)?|AIza)[A-Za-z0-9_-]{12,}",
    r"\bgh[pousr]_[A-Za-z0-9_-](?:[A-Za-z0-9_-]|\.[A-Za-z0-9_-]){11,}",
    r"\b(?:AKIA|ASIA)[A-Z0-9]{16}\b|\bS[UAON][A-Z2-7]{54,56}\b",
    // A name may have a prefix, as an environment variable has. `seed` takes none:
    // a failing test's `random_seed=42` is evidence. After such a name a Bearer
    // value is masked at any length, and so is the value of a second name.
    concat!(
        r"(?:\b(?:(?:[A-Za-z0-9_-]*[_-])?(?:password|passwd|api[_-]?key|(?:access[_-]?)?token",
        r#"|secret(?:[_-]access[_-]key)?)|seed)["']?[ \t]*[:=][ \t]*(?:Bearer[ \t]+)?)+"#,
        r#"(?:"[^"\r\n]*"|'[^'\r\n]*'|[^\s,'";]+)"#,
    ),
    r"\bBearer[ \t]+[A-Za-z0-9._~+/=-]{12,}",
    r"\b(?:https?|nats|tls)://[^\s/:@]+:[^\s/@]+@",
    r#"(?:/(?:home|Users)/|[A-Z]:\\Users\\)[^\s"'<>]+"#,
];

static SENSITIVE: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    let shape = |s: &&str| Regex::new(&format!("(?is){s}")).expect("sensitive pattern");
    SHAPES.iter().map(shape).collect()
});

/// The byte ranges of `SHAPES` in `s`, in order. Each shape is looked for in the whole
/// text and ranges that overlap become one, so a name assignment that ends inside a
/// longer secret does not leave the rest of it readable (hgl-ai#3460).
fn spans(s: &str) -> Vec<Range<usize>> {
    let found = SENSITIVE.iter().flat_map(|shape| shape.find_iter(s));
    let mut found: Vec<_> = found.map(|m| m.range()).collect();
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

    /// The case list of hgl-ai#2982 and hgl-ai#3460. The units that mask keep this file
    /// the same.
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

    #[test]
    fn quoted_text_keeps_its_lines_hides_controls_and_stops_at_its_bound() {
        let shown = quoted("a\n\t`b`\u{202e}\u{7}c\n\n", 100);
        assert_eq!(shown, "> a\n> \t`b`\u{fffd}\u{fffd}c\n");
        let cut = quoted("éé\nsecond", 3);
        assert_eq!(cut, "> é\n> … (cut here; the receipt has the rest)\n");
    }
}
