//! How this unit lays out masked text: the escapes and the cut of one line. The masking
//! rule is the kit's.

use hgl_ai_kit::redact::redact;
use regex::Regex;
use std::sync::LazyLock;

/// Characters a rendered line shows only escaped: Unicode other (control,
/// format, surrogate, private, unassigned), marks and separators but the space.
/// The regex crate's tables are pinned by `Cargo.lock`, so the set does not
/// change with the toolchain as `str::escape_debug`'s does (hgl-ai#376).
const UNPLAIN: &str = r"\p{C}\p{M}\p{Z}";

static ESCAPED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r#"[{UNPLAIN}\\'"&&[^ ]]"#)).expect("escaped class"));

/// Escape `s` for one line: quote backslashes and quotes, and write each
/// character of `UNPLAIN` as `\t`, `\r`, `\n`, `\0` or `\u{hex}`.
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
