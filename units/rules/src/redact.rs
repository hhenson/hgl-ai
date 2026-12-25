//! How this unit lays out a text on one line. The masking rule is the kit's (hgl-ai#3528).

use hgl_ai_kit::redact::{is_credential, redact};
use regex::Regex;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

/// Characters a rendered line shows only escaped: Unicode other (control,
/// format, surrogate, private, unassigned), marks and separators but the space.
/// The regex crate's tables are pinned by `Cargo.lock`, so the set does not
/// change with the toolchain as `str::escape_debug`'s does (hgl-ai#376).
const UNPLAIN: &str = r"\p{C}\p{M}\p{Z}";

static ESCAPED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r#"[{UNPLAIN}\\'"&&[^ ]]"#)).expect("escaped class"));

static UNPLAIN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"[{UNPLAIN}&&[^ ]]")).expect("unplain class"));

fn escape_char(c: char) -> String {
    match c {
        '\\' | '\'' | '"' => format!("\\{c}"),
        '\t' => r"\t".to_owned(),
        '\r' => r"\r".to_owned(),
        '\n' => r"\n".to_owned(),
        '\0' => r"\0".to_owned(),
        c => format!("\\u{{{:x}}}", c as u32),
    }
}

/// Escape `s` for one line: quote backslashes and quotes, and write each
/// character is_plain rejects as `\t`, `\r`, `\n`, `\0` or `\u{hex}`.
pub fn escape(s: &str) -> String {
    ESCAPED_RE
        .replace_all(s, |m: &regex::Captures<'_>| {
            m[0].chars().map(escape_char).collect::<String>()
        })
        .into_owned()
}

/// Escape control, format, combining, and non-space separator characters without
/// quoting backslashes or quotes (for already-serialized JSON previews).
pub fn escape_unplain(s: &str) -> String {
    UNPLAIN_RE
        .replace_all(s, |m: &regex::Captures<'_>| {
            m[0].chars().map(escape_char).collect::<String>()
        })
        .into_owned()
}

/// Assign a distinct redacted display name for each raw key in order,
/// preserving unmasked keys and disambiguating masked collisions with `#2`, `#3`, ...
pub fn distinct_keys<'a>(keys: impl IntoIterator<Item = &'a str>) -> BTreeMap<&'a str, String> {
    let mut used = BTreeSet::new();
    let mut next = BTreeMap::new();
    let mut out = BTreeMap::new();
    let mut masked = Vec::new();
    for key in keys {
        let base = redact(key);
        if base == key {
            used.insert(base.clone());
            out.insert(key, base);
        } else {
            masked.push((key, base));
        }
    }
    for (key, base) in masked {
        let name = if used.insert(base.clone()) {
            base
        } else {
            let n = next.entry(base.clone()).or_insert(2usize);
            loop {
                let candidate = format!("{base}#{n}");
                *n += 1;
                if used.insert(candidate.clone()) {
                    break candidate;
                }
            }
        };
        out.insert(key, name);
    }
    out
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

/// Mask sensitive text and credential-named fields throughout a JSON value,
/// including map keys that carry sensitive text.
pub fn value(v: &Value) -> Value {
    match v {
        Value::String(s) => Value::String(redact(s)),
        Value::Array(items) => Value::Array(items.iter().map(value).collect()),
        Value::Object(map) => {
            let names = distinct_keys(map.keys().map(String::as_str));
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                let v = if is_credential(k) && !v.is_null() {
                    Value::String("[redacted]".into())
                } else {
                    value(v)
                };
                out.insert(names[k.as_str()].clone(), v);
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Mask a value at a key path, redacting the whole value when any path segment names a
/// credential.
pub fn field_value(path: &[&str], v: &Value) -> Value {
    if !v.is_null() && path.iter().any(|segment| is_credential(segment)) {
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
            "github_pat_1234567890abcdef": {"text": "keep"},
            "token=alpha": 1,
            "token=beta": 2,
            "count": 3,
        });
        assert_eq!(
            value(&input),
            serde_json::json!({
                "text": "[redacted] and [redacted]",
                "api_key": "[redacted]",
                "password": null,
                "nested": [{"secret": "[redacted]", "ok": "keep"}],
                "[redacted]": {"text": "keep"},
                "[redacted]#2": 1,
                "[redacted]#3": 2,
                "count": 3,
            })
        );
        assert_eq!(
            field_value(&["extra", "access_token"], &serde_json::json!("raw-value")),
            serde_json::json!("[redacted]")
        );
        assert_eq!(
            field_value(&["ways", "short", "text"], &serde_json::json!("token=abc")),
            serde_json::json!("[redacted]")
        );
        let names = distinct_keys([
            "AIzaSy1234567890abcdef",
            "[redacted]",
            "github_pat_1234567890abcdef",
        ]);
        assert_eq!(names["[redacted]"], "[redacted]");
        assert_eq!(names["AIzaSy1234567890abcdef"], "[redacted]#2");
        assert_eq!(names["github_pat_1234567890abcdef"], "[redacted]#3");
        assert_eq!(
            escape_unplain("a\x1b[2J\u{9b}b\"c"),
            r#"a\u{1b}[2J\u{9b}b"c"#
        );
    }

    #[test]
    fn distinct_keys_skips_reserved_suffixes_in_linear_passes() {
        let mut keys: Vec<String> = (0..2000).map(|i| format!("token=k{i:04}")).collect();
        keys.push("[redacted]#2".into());
        keys.push("[redacted]#4".into());
        let names = distinct_keys(keys.iter().map(String::as_str));
        assert_eq!(names["[redacted]#2"], "[redacted]#2");
        assert_eq!(names["[redacted]#4"], "[redacted]#4");
        assert_eq!(names["token=k0000"], "[redacted]");
        assert_eq!(names["token=k0001"], "[redacted]#3");
        assert_eq!(names["token=k0002"], "[redacted]#5");
        assert_eq!(names["token=k1999"], "[redacted]#2002");
        let unique: BTreeSet<&str> = names.values().map(String::as_str).collect();
        assert_eq!(unique.len(), keys.len());
    }
}
