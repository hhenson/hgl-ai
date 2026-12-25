//! Another's text on one line of a terminal. The masking rule is the kit's.

pub use hgl_ai_kit::redact::{is_plain, redact};

/// Another's text for one line of a terminal: sensitive text masked, and each character
/// that [`is_plain`] rejects put as `\u{fffd}`, a line end or a tab as a space.
pub fn line(s: &str) -> String {
    let shown = |c: char| match c {
        '\n' | '\r' | '\t' => ' ',
        c if is_plain(c.encode_utf8(&mut [0; 4])) => c,
        _ => '\u{fffd}',
    };
    redact(s).chars().map(shown).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_shows_no_secret_and_no_control_character() {
        let raw = "a b\n\u{1b}[1mé\u{202e}\u{a0}e\u{301}\r\ttoken=abc123 \\ \"c\"";
        let shown = "a b \u{fffd}[1mé\u{fffd}\u{fffd}e\u{fffd}  [redacted] \\ \"c\"";
        assert_eq!(line(raw), shown);
    }
}
