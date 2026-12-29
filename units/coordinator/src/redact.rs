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

/// The line that ends a quote which does not have the whole text.
pub const QUOTE_CUT: &str = "> … (cut here; the receipt has the rest)\n";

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
    fn quoted_text_keeps_its_lines_hides_controls_and_stops_at_its_bound() {
        let shown = quoted("a\n\t`b`\u{202e}\u{7}c\n\n", 100);
        assert_eq!(shown, "> a\n> \t`b`\u{fffd}\u{fffd}c\n");
        let cut = quoted("éé\nsecond", 3);
        assert_eq!(cut, "> é\n> … (cut here; the receipt has the rest)\n");
    }
}
