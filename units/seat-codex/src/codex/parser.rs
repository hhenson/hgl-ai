//! The `codex` arm of v2's `Parser` (`crates/seats/src/adapter.rs`): what Codex's
//! `exec --json` says about the session, success and quota refusals.

use serde_json::Value;

use hgl_ai_kit::adaptor::turn::{Parsed, is_network, is_quota, is_rate_limit, str_at};
#[derive(Debug, Default)]
pub struct Parser {
    p: Parsed,
    quota_hint: bool,
    rate_limit_hint: bool,
}

impl Parser {
    pub fn new() -> Self {
        Self::default()
    }

    /// The session id seen so far.
    pub fn session_id(&self) -> Option<&str> {
        self.p.session_id.as_deref()
    }

    /// The tokens of the result, once seen.
    pub fn tokens(&self) -> Option<(Option<u64>, Option<u64>)> {
        (self.p.input_tokens.is_some() || self.p.output_tokens.is_some())
            .then_some((self.p.input_tokens, self.p.output_tokens))
    }

    /// Added (cmd.seat.run.v1 `limit`): the fields of a limit line, once the stream has
    /// said that the allowance is spent or a rate limit holds.
    pub fn limit(&self) -> Option<serde_json::Map<String, Value>> {
        if !self.quota_hint && !self.rate_limit_hint {
            return None;
        }
        let mut m = serde_json::Map::new();
        m.insert("line".into(), "limit".into());
        m.insert("quota".into(), self.quota_hint.into());
        m.insert("rate_limit".into(), self.rate_limit_hint.into());
        Some(m)
    }

    pub fn line(&mut self, line: &str) {
        let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
            self.p.activity = true;
            return;
        };
        let quiet = matches!(
            str_at(&v, "type"),
            Some("thread.started" | "turn.started" | "error" | "turn.failed")
        );
        self.p.activity |= !quiet;
        self.codex(&v);
    }
    fn codex(&mut self, v: &Value) {
        match str_at(v, "type") {
            Some("thread.started") => {
                if let Some(id) = str_at(v, "thread_id").filter(|s| super::session::id_ok(s)) {
                    self.p.session_id = Some(id.to_string());
                }
            }
            Some("turn.completed") => {
                self.p.input_tokens = v["usage"]["input_tokens"].as_u64();
                self.p.output_tokens = v["usage"]["output_tokens"].as_u64();
                if self.p.result_ok.is_none() {
                    self.p.result_ok = Some(true);
                }
            }
            Some("turn.failed") => {
                self.p.result_ok = Some(false);
                let msg = v
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("turn failed");
                self.error(msg);
            }
            Some("error") => {
                let msg = str_at(v, "message").unwrap_or("error");
                self.error(msg);
            }
            _ => {}
        }
    }
    fn error(&mut self, msg: &str) {
        if is_quota(msg) {
            self.quota_hint = true;
        }
        if is_rate_limit(msg) {
            self.quota_hint = true;
            self.rate_limit_hint = true;
        }
        let msg: String = msg.chars().take(500).collect();
        self.p.error = Some(msg);
    }

    /// The verdict once the process ended (`exited_ok`: exit status 0). A quota refusal is
    /// known from the runtime's error protocol.
    pub fn finish(mut self, exited_ok: bool, stderr_tail: &str) -> Parsed {
        let success = exited_ok && self.p.result_ok == Some(true);
        if !success {
            // A network error is a passing cause a written rule may retry; it is read
            // from the structured error and the CLI's own last lines only (hgl-ai#1023).
            self.p.network =
                is_network(self.p.error.as_deref().unwrap_or("")) || is_network(stderr_tail);
            self.p.quota = self.quota_hint;
            self.p.rate_limit = self.rate_limit_hint;
            // A structured rejection before work began. A stream that
            // failed after reporting work is not a vendor refusal.
            self.p.refused = !self.p.activity
                && self.p.result_ok == Some(false)
                && !self.p.quota
                && !self.p.network;
        }
        self.p
    }
}

#[cfg(test)]
mod tests {
    //! The success fixture is a capture of one `reply with OK` turn (codex-cli 0.155.1),
    //! trimmed, ids and paths replaced. `*.synthetic.jsonl` are hand-written in the same
    //! shapes; no real refusal was triggered. `codex-crash.synthetic.jsonl` is an ordinary
    //! failure that mentions 429 or quota. v2's tests, the codex arm.
    use super::*;

    const CODEX_OK: &str = include_str!("../../fixtures/codex-ok.jsonl");
    const CODEX_QUOTA: &str = include_str!("../../fixtures/codex-quota.synthetic.jsonl");
    const CODEX_CRASH: &str = include_str!("../../fixtures/codex-crash.synthetic.jsonl");

    fn parse(text: &str, exited_ok: bool, stderr: &str) -> Parsed {
        let mut p = Parser::new();
        text.lines().for_each(|l| p.line(l));
        p.finish(exited_ok, stderr)
    }

    #[test]
    fn real_successes() {
        let c = parse(CODEX_OK, true, "Reading additional input from stdin...\n");
        assert_eq!((c.input_tokens, c.output_tokens), (Some(15954), Some(5)));
        assert_eq!(
            c.session_id.as_deref(),
            Some("00000000-0000-4000-8000-000000000002")
        );
        assert!(c.success(true) && !c.quota && !c.refused);
        assert!(!c.success(false), "a non-zero exit is never a success");
    }

    #[test]
    fn quota_refusals() {
        assert!(!parse("", false, "ERROR: You've hit your usage limit.").quota);
        let p = parse(CODEX_QUOTA, false, "");
        assert!(p.quota);
        assert!(!p.success(false) && !p.refused);
        assert!(p.session_id.is_some());
        assert!(p.error.is_some());
    }
    #[test]
    fn a_foreign_typed_error_on_stderr_is_not_quota() {
        assert!(
            !parse(
                "",
                false,
                r#"AGY_ERROR: {"message":"Third-party quota reached"}"#
            )
            .quota
        );
    }

    #[test]
    fn passing_causes_are_read_only_from_a_failed_turn() {
        let network = r#"{"type":"turn.failed","error":{"message":"network error: connection reset by peer"}}"#;
        let p = parse(network, false, "");
        assert!(p.network && !p.rate_limit && !p.quota, "{p:?}");
        assert!(!parse(CODEX_OK, true, "").network);
        assert!(parse("", false, "error: could not resolve host: example.invalid").network);
        assert!(!parse("", false, "fatal: unable to open file").network);
        let limited = r#"{"type":"error","message":"too many requests"}"#;
        assert!(parse(limited, false, "").rate_limit);
        assert!(!parse(&format!("{limited}\n{CODEX_OK}"), true, "").rate_limit);
    }
    /// Carbon's false positives (hgl-ai PR 1): "429" or "quota" in ordinary failures.
    #[test]
    fn ordinary_failures_that_mention_429_or_quota_are_not_quota() {
        let p = parse(
            CODEX_CRASH,
            false,
            "thread 'main' panicked at src/lib.rs:429:5\nquota.rs: test failed; commit 8a5c429f",
        );
        assert!(!p.quota, "{p:?}");
        assert!(p.error.is_some());
        assert!(p.activity && !p.refused, "{p:?}");
    }

    #[test]
    fn plain_failures_are_not_quota() {
        let p = parse(
            r#"{"type":"turn.failed","error":{"message":"stream disconnected"}}"#,
            false,
            "",
        );
        assert!(!p.quota);
        assert_eq!(p.error.as_deref(), Some("stream disconnected"));
        let crash = r#"{"type":"turn.failed","error":{"message":"permission denied"}}"#;
        let p = parse(crash, false, "panic: index out of range");
        assert!(!p.quota && !p.success(false) && p.refused);
        let p = parse("", false, "segmentation fault");
        assert!(!p.refused && !p.quota && p.result_ok.is_none());
    }
}
