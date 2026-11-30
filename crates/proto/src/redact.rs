//! Redaction for diagnostics and model evidence.

use regex::Regex;
use std::sync::LazyLock;

static SENSITIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?is)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|\z)",
        r"|(?i:\b(?:github_pat_|gh[pousr]_|sk-(?:proj-|ant-)?|AIza)[A-Za-z0-9_-]{12,})",
        r"|\b(?:AKIA|ASIA)[A-Z0-9]{16}\b|\bS[UAON][A-Z2-7]{54,56}\b",
        r#"|(?i:\b(?:password|passwd|api[_-]?key|(?:access[_-]?)?token|secret|seed)["']?[ \t]*[:=][ \t]*)"#,
        r#"(?:"[^"\r\n]*"|'[^'\r\n]*'|[^\s,'";]+)"#,
        r"|(?i:\bBearer[ \t]+[A-Za-z0-9._~+/=-]{12,})",
        r#"|(?i:(?:/(?:home|Users)/|[A-Z]:\\Users\\)[^\s"'<>]+)"#,
        r"|(?i:\b(?:https?|nats|tls)://[^\s/:@]+:[^\s/@]+@)"
    ))
    .expect("credential patterns")
});

/// Mask known credential shapes and local home paths.
pub fn redact(s: &str) -> String {
    SENSITIVE.replace_all(s, "[redacted]").into_owned()
}

pub fn redact_patch(patch: &str) -> String {
    SENSITIVE
        .replace_all(patch, |capture: &regex::Captures<'_>| {
            let mut replacement = String::from("[redacted]");
            // Preserve the diff row markers and line count when a secret spans rows.
            for row in capture[0].split('\n').skip(1) {
                replacement.push('\n');
                if let Some(marker @ (' ' | '+' | '-')) = row.chars().next() {
                    replacement.push(marker);
                }
                replacement.push_str("[redacted]");
            }
            replacement
        })
        .into_owned()
}

/// Characters a rendered line shows only escaped: Unicode other (control,
/// format, surrogate, private, unassigned), marks and separators but the space.
/// The regex crate's tables are pinned by `Cargo.lock`, so the set does not
/// change with the toolchain as `str::escape_debug`'s does (hgl-ai#376).
const UNPLAIN: &str = r"\p{C}\p{M}\p{Z}";

static UNPLAIN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!("[{UNPLAIN}&&[^ ]]")).expect("unplain class"));

static ESCAPED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r#"[{UNPLAIN}\\'"&&[^ ]]"#)).expect("escaped class"));

/// Whether [`escape`] leaves `s` unchanged but for backslashes and quotes.
pub fn is_plain(s: &str) -> bool {
    !UNPLAIN_RE.is_match(s)
}

/// Escape `s` for one line: quote backslashes and quotes, and write each
/// character [`is_plain`] rejects as `\t`, `\r`, `\n`, `\0` or `\u{hex}`.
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

/// Mask sensitive text, escape control characters and bound the rendered bytes.
pub fn single_line(s: &str, max_bytes: usize) -> String {
    let mut escaped = escape(&redact(s));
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

    #[test]
    fn single_line_bounds_and_redacts_git_errors() {
        let token = "synthetic".repeat(4);
        let tail = "é".repeat(100);
        let error = format!("git fetch failed:\n\x1b[31m remote rejected Bearer {token} {tail}");
        let diagnostic = single_line(&error, 80);
        assert!(
            diagnostic.starts_with(r"git fetch failed:\n\u{1b}[31m remote rejected [redacted] ")
        );
        assert!(!diagnostic.contains(&token));
        assert!(diagnostic.len() <= 80);
        assert!(diagnostic.ends_with('…'));
    }

    #[test]
    fn escape_is_fixed_for_marks_and_invisible_characters() {
        let raw = "a\\b'c\"d\t\r\n\0\u{1b}\u{7f}\u{85} e\u{301}\u{301}\u{200b}\u{200e}\u{202e}\u{2028}\u{a0}\u{feff}\u{fe0f}\u{e000}\u{10ffff} é";
        assert_eq!(
            escape(raw),
            r#"a\\b\'c\"d\t\r\n\0\u{1b}\u{7f}\u{85} e\u{301}\u{301}\u{200b}\u{200e}\u{202e}\u{2028}\u{a0}\u{feff}\u{fe0f}\u{e000}\u{10ffff} é"#
        );
        // A leading mark too, which `escape_debug` treats apart from the rest.
        assert_eq!(escape("\u{301}x"), r"\u{301}x");
        assert!(is_plain(r#"plain \ 'quoted' "text" é"#));
        for c in [
            "\n", "\u{301}", "\u{202e}", "\u{2028}", "\u{a0}", "\u{fe0f}",
        ] {
            assert!(!is_plain(c), "{c:?}");
            assert!(is_plain(&escape(c)));
        }
    }
}
