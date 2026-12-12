//! Text from the hub made safe to show: credentials and home paths redacted, control
//! characters escaped for one-line fields, and every string bounded before it reaches
//! the page (hgl-ai#728).

use hgl_ai_proto::redact::{escape, is_plain, redact};

/// Redact, escape what is not plain (control, format and line-break characters) and
/// bound the bytes. For a field the page shows on one line.
pub fn clean(text: &str, max_bytes: usize) -> String {
    let text = redact(text);
    let text = if is_plain(&text) { text } else { escape(&text) };
    clip(text, max_bytes)
}

/// Redact and bound a multi-line document, leaving its Markdown for the renderer.
pub fn clean_doc(text: &str, max_bytes: usize) -> String {
    clean_doc_clipped(text, max_bytes).0
}

/// [`clean_doc`], and whether bounding removed text from the redacted document.
pub fn clean_doc_clipped(text: &str, max_bytes: usize) -> (String, bool) {
    let text = redact(text);
    let clipped = text.len() > max_bytes;
    (clip(text, max_bytes), clipped)
}

fn clip(mut text: String, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text;
    }
    let suffix = if max_bytes >= '…'.len_utf8() {
        "…"
    } else {
        ""
    };
    let mut end = max_bytes - suffix.len();
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str(suffix);
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_and_home_paths_never_reach_the_page() {
        // Built from pieces so the source carries no local-path literal (the hygiene
        // gate scans added lines), as crates/gh/src/precheck.rs does for its own test.
        let home = format!("/{}/{}/work", "home", "someone");
        let raw = format!("ok ghp_abcdefghijklmnop token=synthetic-secret {home}");
        let out = clean(&raw, 4096);
        assert!(!out.contains("ghp_"), "{out}");
        assert!(!out.contains("synthetic-secret"), "{out}");
        assert!(!out.contains(&home), "{out}");
        assert!(out.contains("ok "), "{out}");
    }

    #[test]
    fn one_line_fields_escape_control_and_are_bounded() {
        let out = clean("a\nb\u{202e}c", 64);
        assert_eq!(out, r"a\nb\u{202e}c");
        let long = "é".repeat(100);
        let out = clean(&long, 25);
        assert!(out.len() <= 25 && out.ends_with('…'), "{out}");
        assert!(out.is_char_boundary(out.len()));
    }

    #[test]
    fn documents_keep_their_lines_and_are_bounded() {
        let out = clean_doc("# Runbook\n\n- tick\n", 4096);
        assert_eq!(out, "# Runbook\n\n- tick\n");
        let out = clean_doc(&"x".repeat(50), 20);
        assert_eq!(out.len(), 20);
        assert!(out.ends_with('…'));
    }

    #[test]
    fn the_clipped_flag_follows_the_redacted_text() {
        // Redaction shortens this below the bound: nothing was removed.
        let raw = format!("a token={}", "x".repeat(100));
        let redacted = clean_doc(&raw, 4096);
        assert!(redacted.len() < 40, "{redacted}");
        let (out, clipped) = clean_doc_clipped(&raw, 40);
        assert_eq!(out, redacted);
        assert!(!clipped);
        let (out, clipped) = clean_doc_clipped(&"y".repeat(50), 40);
        assert!(clipped && out.len() == 40, "{out}");
        assert!(!clean_doc_clipped(&"y".repeat(40), 40).1);
    }
}
