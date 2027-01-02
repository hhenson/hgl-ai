//! How this unit lays out masked text. The masking rule is the kit's.

use hgl_ai_kit::redact::{escape, redact};
use regex::Regex;
use std::sync::LazyLock;

pub use hgl_ai_kit::redact::{cut as bound, single_line};

/// Mask sensitive text and escape control characters.
pub fn line(s: &str) -> String {
    escape(&redact(s))
}

static HIDDEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{C}\u{2028}\u{2029}&&[^\t]]").expect("hidden class"));

static SUMMARY_ESCAPE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"\\([\\'"nrt])"#).expect("summary escapes"));

/// Roles writes the turn summary as one escaped line of at most 8192 bytes.
/// Restore its layout while leaving escaped control characters visible.
pub fn turn_summary(body: &serde_json::Value) -> Option<String> {
    let summary = body["summary"].as_str()?;
    let mut text = SUMMARY_ESCAPE
        .replace_all(summary, |m: &regex::Captures<'_>| match &m[1] {
            "n" => "\n",
            "r" => "\r",
            "t" => "\t",
            "'" => "'",
            "\"" => "\"",
            _ => "\\",
        })
        .into_owned();
    // An older end does not say whether its summary was cut. A UTF-8 cut can
    // leave up to three unused bytes before the ellipsis.
    let cut = body["summary_truncated"]
        .as_bool()
        .unwrap_or_else(|| summary.len() >= 8189 && summary.ends_with('…'));
    if cut {
        text.push_str("\n… (cut in the turn record)");
    }
    (!text.trim().is_empty()).then_some(text)
}

/// The line that ends a quote which does not have the whole text.
pub const QUOTE_CUT: &str = "> … (cut here; the receipt has the rest)\n";

/// Mask sensitive text and take control and hidden characters out.
pub fn plain(s: &str) -> String {
    HIDDEN.replace_all(&redact(s), "").replace('\t', "")
}

/// Render multiline display data without terminal controls.
pub fn multiline(s: &str) -> String {
    let safe = redact(s).replace("\r\n", "\n");
    safe.split('\n')
        .map(|line| HIDDEN.replace_all(line, "\u{fffd}"))
        .collect::<Vec<_>>()
        .join("\n")
}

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
        out.push_str(QUOTE_CUT);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_summary_restores_paragraphs_and_marks_a_cut_in_the_event() {
        let words = "First paragraph.\n\nKeep the literal \\n and \"quotes\".";
        let turn = serde_json::json!({"summary": escape(words)});
        assert_eq!(turn_summary(&turn).as_deref(), Some(words));
        for blank in ["", " ", "\t\n\r\n"] {
            let turn = serde_json::json!({"summary": escape(blank)});
            assert_eq!(turn_summary(&turn), None);
        }

        let words = format!("{}\n\nNext paragraph.", "é".repeat(4094));
        let turn = serde_json::json!({"summary": single_line(&words, 8192)});
        assert!(
            turn_summary(&turn)
                .unwrap()
                .ends_with("\n… (cut in the turn record)")
        );

        // The end's own word goes before the guess by length.
        let turn = serde_json::json!({"summary": turn["summary"], "summary_truncated": false});
        assert!(
            !turn_summary(&turn)
                .unwrap()
                .contains("cut in the turn record")
        );
        let turn = serde_json::json!({"summary": "Short…", "summary_truncated": true});
        assert_eq!(
            turn_summary(&turn).as_deref(),
            Some("Short…\n… (cut in the turn record)")
        );
    }

    #[test]
    fn quoted_text_keeps_its_lines_hides_controls_and_stops_at_its_bound() {
        let shown = quoted("a\n\t`b`\u{202e}\u{7}c\n\n", 100);
        assert_eq!(shown, "> a\n> \t`b`\u{fffd}\u{fffd}c\n");
        let cut = quoted("éé\nsecond", 3);
        assert_eq!(cut, "> é\n> … (cut here; the receipt has the rest)\n");
    }
}
