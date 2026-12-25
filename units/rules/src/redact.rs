//! How this unit lays out a text on one line. The masking rule is the kit's (hgl-ai#3528).

use hgl_ai_kit::redact::{is_credential, redact};
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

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

/// Mask sensitive text and credential-named fields throughout a JSON value.
pub fn value(v: &Value) -> Value {
    match v {
        Value::String(s) => Value::String(redact(s)),
        Value::Array(items) => Value::Array(items.iter().map(value).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    let v = if is_credential(k) && !v.is_null() {
                        Value::String("[redacted]".into())
                    } else {
                        value(v)
                    };
                    (k.clone(), v)
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Mask a value at a dotted key path, redacting the whole value when any key segment names a
/// credential.
pub fn field_value(path: &str, v: &Value) -> Value {
    if !v.is_null() && path.split('.').any(is_credential) {
        Value::String("[redacted]".into())
    } else {
        value(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_masked_then_escaped_then_cut() {
        let text = "a 'b'\ntoken=fixture end";
        assert_eq!(single_line(text, 80), r"a \'b\'\n[redacted] end");
        assert_eq!(single_line(text, 12), r"a \'b\'\n…");
    }

    #[test]
    fn json_values_redact_secrets_and_credential_fields() {
        let home = ["/", "home", "/alice/secret.key"].concat();
        let input = serde_json::json!({
            "text": format!("token=fixture and {home}"),
            "api_key": "plain-secret",
            "password": null,
            "nested": [{"secret": "nested-secret", "ok": "keep"}],
            "count": 3,
        });
        assert_eq!(
            value(&input),
            serde_json::json!({
                "text": "[redacted] and [redacted]",
                "api_key": "[redacted]",
                "password": null,
                "nested": [{"secret": "[redacted]", "ok": "keep"}],
                "count": 3,
            })
        );
        assert_eq!(
            field_value("extra.access_token", &serde_json::json!("raw-value")),
            serde_json::json!("[redacted]")
        );
        assert_eq!(
            field_value("ways.short.text", &serde_json::json!("token=abc")),
            serde_json::json!("[redacted]")
        );
    }
}
