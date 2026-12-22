//! Redaction for diagnostics and model evidence.

use regex::Regex;
use std::sync::LazyLock;

static SENSITIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?is)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|\z)",
        r"|(?i:\b(?:github_pat_|sk-(?:proj-|ant-)?|AIza)[A-Za-z0-9_-]{12,})",
        r"|(?i:\bgh[pousr]_[A-Za-z0-9_-](?:[A-Za-z0-9_-]|\.[A-Za-z0-9_-]){11,})",
        r"|\b(?:AKIA|ASIA)[A-Z0-9]{16}\b|\bS[UAON][A-Z2-7]{54,56}\b",
        // A name can have a prefix, as in DB_PASSWORD. `seed` takes none: a
        // reader needs a test's random_seed (hgl-ai#2982).
        r"|(?i:\b(?:(?:[A-Za-z0-9_-]*[_-])?(?:password|passwd|api[_-]?key",
        r"|(?:access[_-]?)?token|secret(?:[_-]access[_-]key)?)|seed)",
        r#"["']?[ \t]*[:=][ \t]*)"#,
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

    // The rows of hgl-ai#2982.
    #[test]
    fn a_secret_is_masked_under_a_prefixed_name() {
        for secret in [
            "token=abc123",
            "my-token=abc",
            "GITHUB_TOKEN=abc123",
            "DB_PASSWORD=hunter2",
            "HUB_SECRET: hunter2",
            "client_secret=xyz",
            "AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI/K7MDENG",
            "GITHUB_TOKEN=ghp_abcdefghijklmnop1234",
            "__TOKEN=x1",
            "A_B_API_KEY='x y'",
            "seed=42",
        ] {
            assert_eq!(redact(secret), "[redacted]");
            let inside = redact(&format!("env {secret}, then more"));
            assert_eq!(inside, "env [redacted], then more");
        }
        assert_eq!(redact(r#"{"client_secret": "xyz"}"#), r#"{"[redacted]}"#);
        for plain in [
            "random_seed=42",
            "tokens=5",
            "mytoken=5",
            "DB_PASSWORD_FILE=/run/x",
        ] {
            assert_eq!(redact(plain), plain);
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
