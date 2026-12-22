//! Redaction for diagnostics and model evidence.

use regex::Regex;
use std::sync::LazyLock;

static SENSITIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?is)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|\z)",
        r"|(?i:\b(?:github_pat_|sk-(?:proj-|ant-)?|AIza)[A-Za-z0-9_-]{12,})",
        r"|(?i:\bgh[pousr]_[A-Za-z0-9_-](?:[A-Za-z0-9_-]|\.[A-Za-z0-9_-]){11,})",
        r"|\b(?:AKIA|ASIA)[A-Z0-9]{16}\b|\bS[UAON][A-Z2-7]{54,56}\b",
        // A name may have a prefix, as an environment variable has. `seed` takes none:
        // a failing test's `random_seed=42` is evidence.
        r"|(?i:\b(?:(?:[A-Za-z0-9_-]*[_-])?(?:password|passwd|api[_-]?key|(?:access[_-]?)?token",
        r#"|secret(?:[_-]access[_-]key)?)|seed)["']?[ \t]*[:=][ \t]*)"#,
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
/// Characters a rendered line shows only escaped: Unicode other (control,
/// format, surrogate, private, unassigned), marks and separators but the space.
/// The regex crate's tables are pinned by `Cargo.lock`, so the set does not
/// change with the toolchain as `str::escape_debug`'s does (hgl-ai#376).
const UNPLAIN: &str = r"\p{C}\p{M}\p{Z}";

static ESCAPED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r#"[{UNPLAIN}\\'"&&[^ ]]"#)).expect("escaped class"));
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

/// Rendered JSON for a terminal: each character that [`escape`] would escape
/// inside a string becomes its JSON escape, so a reader still gets the value.
pub fn escape_json(json: &str) -> String {
    static HIDDEN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(&format!(r"[{UNPLAIN}&&[^ \n]]")).expect("hidden class"));
    HIDDEN
        .replace_all(json, |m: &regex::Captures<'_>| {
            m[0].encode_utf16()
                .map(|unit| format!("\\u{unit:04x}"))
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
    fn a_secret_whose_name_has_a_prefix_is_masked() {
        for (text, masked) in [
            ("token=abc123", "[redacted]"),
            ("my-token=abc", "[redacted]"),
            ("GITHUB_TOKEN=abc123", "[redacted]"),
            ("DB_PASSWORD=hunter2", "[redacted]"),
            ("HUB_SECRET: hunter2", "[redacted]"),
            ("client_secret=xyz", "[redacted]"),
            ("AWS_SECRET_ACCESS_KEY=synthetic/K7+x", "[redacted]"),
            ("GITHUB_TOKEN=ghp_abcdefghijklmnop1234", "[redacted]"),
            ("__TOKEN=x1", "[redacted]"),
            ("A_B_API_KEY='x y'", "[redacted]"),
            (r#""client_secret": "xyz""#, r#""[redacted]"#),
            ("seed=42", "[redacted]"),
        ] {
            assert_eq!(redact(text), masked, "{text}");
            let line = format!("env: A=1 {text}\nB=2, end");
            assert_eq!(redact(&line), format!("env: A=1 {masked}\nB=2, end"));
        }
        for text in [
            "random_seed=42",
            "tokens=5",
            "mytoken=5",
            "DB_PASSWORD_FILE=/run/x",
        ] {
            assert_eq!(redact(text), text);
        }
    }
}
