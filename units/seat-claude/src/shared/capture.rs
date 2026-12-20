//! The capture sink beside the parser (hgl-ai#728): the runtime's closing summary, the
//! commands and file changes its tool calls made, and the thinking summary it exposed.
//! v2's `crates/seats/src/adapter/capture.rs`, its shared half: `Captured`, the bounds of
//! `crates/proto/src/turns.rs` (`ACTION_MAX`, `THINKING_MAX`, the `Command` arm of
//! `TurnAction`) and the bounded growth of thinking text. Each vendor's arm reads its own
//! stream shapes (`claude::capture`).
//!
//! Every arm is best effort: a runtime that emits a shape this does not know contributes
//! nothing, never an error. Thinking text is model output: its reader redacts it.
//! Not carried: `LiveCapture`, the running turn's tail that v2's bridge read beside the
//! turn in its own process; cmd.seat.run.v1 has no line for it.

use serde::Serialize;

/// The most commands one capture keeps (v2 `ACTION_MAX`).
pub const ACTION_MAX: usize = 128;
/// The most thinking text one capture keeps, in bytes (v2 `THINKING_MAX`).
pub const THINKING_MAX: usize = 16 << 10;

/// What a turn did: v2's `TurnAction`, the arm a capture writes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum TurnAction {
    /// A command the runtime ran.
    Command {
        at: String,
        argv: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        exit: Option<i32>,
    },
}

impl TurnAction {
    pub fn at(&self) -> &str {
        match self {
            Self::Command { at, .. } => at,
        }
    }
}

/// Thinking text one runtime exposed, before its reader redacts and bounds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CapturedThinking {
    /// `summary` for the runtime's own reasoning summary, `full` for thinking text.
    pub kind: &'static str,
    pub text: String,
    pub truncated: bool,
}

/// What one turn's stream yielded.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Captured {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    pub actions: Vec<TurnAction>,
    pub files_changed: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<CapturedThinking>,
}

pub struct Capture {
    enabled: bool,
    captured: Captured,
}

impl Capture {
    pub fn new(enabled: bool) -> Self {
        Capture {
            enabled,
            captured: Captured::default(),
        }
    }

    /// Read one line of the stream with the vendor's `arm`.
    pub fn line(&mut self, line: &str, arm: impl FnOnce(&mut Self, &serde_json::Value)) {
        if !self.enabled {
            return;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
            return;
        };
        arm(self, &v);
    }

    pub fn finish(self) -> Captured {
        self.captured
    }

    pub fn command(&mut self, argv: &str, exit: Option<i32>) {
        let argv = argv.trim();
        if argv.is_empty() {
            return;
        }
        if self.captured.actions.len() < ACTION_MAX {
            self.captured.actions.push(TurnAction::Command {
                at: super::stamp::utc_now_stamp(),
                argv: argv.to_string(),
                exit,
            });
        }
    }

    pub fn files(&mut self, n: u64) {
        self.captured.files_changed = self.captured.files_changed.saturating_add(n.max(1));
    }

    pub fn summary(&mut self, text: &str) {
        if !text.trim().is_empty() {
            self.captured.summary = Some(text.to_string());
        }
    }

    /// A complete thinking block: appended after the previous one.
    pub fn thinking(&mut self, kind: &'static str, text: &str) {
        self.grow_thinking(kind, text, true);
    }

    /// A streamed thinking delta: a continuation of the current block.
    pub fn thinking_delta(&mut self, kind: &'static str, text: &str) {
        self.grow_thinking(kind, text, false);
    }

    /// Append thinking text, bounded at [`THINKING_MAX`]; `separate` starts a new block
    /// with a blank line. The raw text is kept until its reader redacts it.
    ///
    /// Once the bound is reached, capture stops and the trailing whitespace-delimited
    /// token is dropped; a quoted span with spaces counts as one token. A token cut in
    /// half can no longer be recognized as a credential or a path (a URL losing the `@`
    /// of its authority, a quoted value losing its closing quote), so it must not reach
    /// the sanitizer.
    fn grow_thinking(&mut self, kind: &'static str, text: &str, mut separate: bool) {
        if if separate {
            text.trim().is_empty()
        } else {
            text.is_empty()
        } {
            return;
        }
        let t = self
            .captured
            .thinking
            .get_or_insert_with(|| CapturedThinking {
                kind,
                text: String::new(),
                truncated: false,
            });
        if t.truncated {
            return;
        }
        if t.text.is_empty() {
            separate = false;
        }
        let sep = if separate { "\n\n" } else { "" };
        if t.text.len() + sep.len() + text.len() > THINKING_MAX {
            t.truncated = true;
            if t.text.len() + sep.len() <= THINKING_MAX {
                t.text.push_str(sep);
                let room = THINKING_MAX - t.text.len();
                let end = floor_char_boundary(text, room);
                t.text.push_str(&text[..end]);
            }
            trim_partial_token(&mut t.text);
            return;
        }
        t.text.push_str(sep);
        t.text.push_str(text);
    }
}

/// The largest index at or below `end` that is a UTF-8 boundary of `s`.
fn floor_char_boundary(s: &str, mut end: usize) -> usize {
    end = end.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}

/// Whether the quote at `i` starts a span rather than sitting inside a word (an
/// apostrophe in `don't`, say).
fn starts_span(s: &str, i: usize) -> bool {
    s[..i].chars().next_back().is_none_or(|previous| {
        previous.is_whitespace() || matches!(previous, '=' | '(' | '[' | '{' | ',' | ';' | ':')
    })
}

/// Drop the last whitespace-delimited token of `s`, where a quoted span (backticks
/// included) is one token even when it contains spaces. A token cut at the bound can no
/// longer be masked: a URL loses the `@` of its authority, and a quoted value loses its
/// closing quote, so the sanitizer would see neither. Dropping the whole token is safe.
fn trim_partial_token(s: &mut String) {
    let mut open: Option<char> = None;
    let mut last = None;
    for (i, c) in s.char_indices() {
        match open {
            Some(q) => {
                if c == q {
                    open = None;
                }
            }
            None if matches!(c, '"' | '\'' | '`') && starts_span(s, i) => open = Some(c),
            None if c.is_whitespace() => last = Some(i + c.len_utf8()),
            None => {}
        }
    }
    match last {
        Some(end) => s.truncate(end),
        None => s.clear(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// v2's `a_url_credential_cut_at_the_thinking_boundary_is_dropped`. v2 checked the
    /// text after the turn record's sanitizer, which is not carried (the record is not
    /// the adaptor's): the cut token is already gone from what capture keeps.
    #[test]
    fn a_url_credential_cut_at_the_thinking_boundary_is_dropped() {
        let pad = "a".repeat(THINKING_MAX - 21);
        let raw = format!("{pad} https://user:hunter2@example.com");
        let mut c = Capture::new(true);
        c.thinking("summary", &raw);
        let t = c.finish().thinking.expect("thinking");
        assert!(t.truncated);
        assert!(!t.text.contains("hunter2"), "password survived");
        assert!(!t.text.contains("https://user:"), "url survived");
        assert!(t.text.len() <= THINKING_MAX);
    }

    /// v2's `a_quoted_credential_cut_at_the_thinking_boundary_is_dropped`: when the bound
    /// cuts before the closing quote, the whole value is dropped, not just its last word.
    #[test]
    fn a_quoted_credential_cut_at_the_thinking_boundary_is_dropped() {
        let pad = "a".repeat(THINKING_MAX - 20);
        let raw = format!("{pad} password=\"my secret value\"");
        let mut c = Capture::new(true);
        c.thinking("summary", &raw);
        let t = c.finish().thinking.expect("thinking");
        assert!(t.truncated);
        assert!(!t.text.contains("password=\""), "opening value kept");
        assert!(!t.text.contains("\"my "), "part of the value kept");
    }

    /// v2's `the_live_tail_rolls_on_past_the_record_cap`, its record half: the first
    /// [`ACTION_MAX`] commands are kept. The live tail is not carried (see the module).
    #[test]
    fn the_record_keeps_the_first_commands() {
        let mut c = Capture::new(true);
        for i in 1..=ACTION_MAX + 20 {
            c.command(&format!("step {i}"), None);
        }
        let record = c.finish().actions;
        assert_eq!(record.len(), ACTION_MAX);
        let TurnAction::Command { argv, .. } = &record[ACTION_MAX - 1];
        assert_eq!(argv, &format!("step {ACTION_MAX}"));
    }

    #[test]
    fn a_disabled_capture_reads_nothing() {
        let mut c = Capture::new(false);
        c.line(r#"{"type":"result","result":"ignored"}"#, |_, _| {
            panic!("the arm runs")
        });
        assert_eq!(c.finish(), Captured::default());
    }
}
