//! The `claude` arm of v2's `Parser` (`crates/seats/src/adapter.rs`): what Claude Code's
//! `stream-json` says about the session, success and quota refusals.

use serde_json::Value;

use hgl_ai_kit::adaptor::turn::{Parsed, is_network, is_quota, is_rate_limit, str_at};
use hgl_ai_kit::clock::utc_stamp;

use super::command::DENIED_TOOLS;

/// 9999-12-31T23:59:59Z: the last second a `YYYYMMDDTHHMMSSZ` stamp holds.
const MAX_STAMP_SECONDS: i64 = 253_402_300_799;

/// The longest CLI version string kept from a system event.
const MAX_VERSION: usize = 256;

/// Incremental parser of Claude Code's stream.
#[derive(Debug, Default)]
pub struct Parser {
    p: Parsed,
    quota_hint: bool,
    rate_limit_hint: bool,
    /// Added (cmd.seat.run.v1 `resets`): the reset of the last rejected rate limit.
    resets_hint: Option<String>,
    /// The CLI's version, from its `system` line.
    pub version: Option<String>,
    /// Whether the start event (`init`) came. Others, as of a `SessionStart` hook, can
    /// come before it, with the session's id too.
    pub init: bool,
    /// A tool that a `system` event lists and no run may have (hgl-ai#3686).
    pub denied_tool: Option<&'static str>,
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
        if let Some(r) = &self.resets_hint {
            m.insert("resets".into(), r.clone().into());
        }
        Some(m)
    }

    pub fn line(&mut self, line: &str) {
        let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
            self.p.activity = true;
            return;
        };
        let quiet = matches!(
            str_at(&v, "type"),
            Some("system" | "rate_limit_event" | "result")
        ) || refusal_text(&v);
        self.p.activity |= !quiet;
        self.claude(&v);
    }

    fn claude(&mut self, v: &Value) {
        // The contract's strings have a character at least: an empty one is none.
        if let Some(id) = str_at(v, "session_id").filter(|s| !s.is_empty()) {
            self.p.session_id = Some(id.to_string());
        }
        match str_at(v, "type") {
            Some("system") => {
                self.init |= str_at(v, "subtype") == Some("init");
                if let Some(version) = str_at(v, "claude_code_version")
                    .filter(|s| !s.trim().is_empty() && s.len() <= MAX_VERSION)
                {
                    self.version = Some(version.to_string());
                }
                if let Some(tools) = v["tools"].as_array() {
                    let denied = DENIED_TOOLS
                        .into_iter()
                        .find(|d| tools.iter().any(|t| t == d));
                    self.denied_tool = self.denied_tool.or(denied);
                }
            }
            Some("rate_limit_event") => {
                let status = v.pointer("/rate_limit_info/status").and_then(Value::as_str);
                if status == Some("rejected") {
                    self.quota_hint = true;
                    self.rate_limit_hint = true;
                    self.resets_hint = v
                        .pointer("/rate_limit_info/resetsAt")
                        .and_then(Value::as_i64)
                        // A stamp has a year of four digits: 0000 to 9999 (an epoch in
                        // milliseconds is out of it, and is no reset).
                        .filter(|s| (0..=MAX_STAMP_SECONDS).contains(s))
                        .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
                        .map(utc_stamp);
                }
            }
            Some("result") => {
                self.p.input_tokens = v["usage"]["input_tokens"].as_u64();
                self.p.output_tokens = v["usage"]["output_tokens"].as_u64();
                let is_error = v.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                self.p.result_ok = Some(!is_error);
                if is_error {
                    // A turn that failed part way has no `result`: `errors` says why.
                    let errors: Vec<&str> = v["errors"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .filter(|e| !e.trim().is_empty())
                        .collect();
                    let errors = errors.join("; ");
                    let msg = str_at(v, "result")
                        .or(Some(errors.as_str()).filter(|e| !e.is_empty()))
                        .or(str_at(v, "subtype"))
                        .unwrap_or("error result");
                    self.error(msg);
                    if v.get("api_error_status").and_then(Value::as_u64) == Some(429) {
                        self.quota_hint = true;
                        self.rate_limit_hint = true;
                    }
                }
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
            if self.p.quota || self.p.rate_limit {
                self.p.resets = self.resets_hint;
            }
            // Added (cmd.seat.run.v1 `refused`): an error result before work began that is
            // neither a spent allowance nor a passing cause. A turn that failed after
            // some work is not a vendor refusal (#3020).
            self.p.refused = !self.p.activity
                && self.p.result_ok == Some(false)
                && !self.p.quota
                && !self.p.network;
        }
        self.p
    }
}

/// The CLI's own message in the model's place, which gives a vendor's refusal before the
/// error result (2.1.354). It is the refusal protocol, not work.
fn refusal_text(v: &Value) -> bool {
    str_at(v, "type") == Some("assistant") && v["message"]["model"] == "<synthetic>"
}

#[cfg(test)]
mod tests {
    //! The success fixture is a capture of one `reply with OK` turn (claude 2.1.332),
    //! trimmed, ids and paths replaced. `*.synthetic.jsonl` are hand-written in the same
    //! shapes; no real refusal was triggered. `claude-crash.synthetic.jsonl` is an ordinary
    //! failure that mentions 429 or quota. v2's tests, the claude arm.
    use super::*;

    const CLAUDE_OK: &str = include_str!("../../fixtures/claude-ok.jsonl");
    const CLAUDE_QUOTA: &str = include_str!("../../fixtures/claude-quota.synthetic.jsonl");
    const CLAUDE_CRASH: &str = include_str!("../../fixtures/claude-crash.synthetic.jsonl");

    fn parse(text: &str, exited_ok: bool, stderr: &str) -> Parsed {
        let mut p = Parser::new();
        text.lines().for_each(|l| p.line(l));
        p.finish(exited_ok, stderr)
    }

    #[test]
    fn real_successes() {
        let c = parse(CLAUDE_OK, true, "");
        assert_eq!(
            c.session_id.as_deref(),
            Some("00000000-0000-4000-8000-000000000001")
        );
        assert!(c.success(true) && !c.quota && !c.refused);
        assert!(!c.success(false), "a non-zero exit is never a success");
    }

    /// hgl-ai#3686: the start event's own list, and no text that names the tool.
    #[test]
    fn a_denied_tool_is_read_from_the_start_event() {
        for (line, denied) in [
            (r#"{"type":"system","tools":["Bash","ListAgents"]}"#, true),
            (r#"{"type":"system","tools":["Bash","SendMessage"]}"#, false),
            (r#"{"type":"system"}"#, false),
            (r#"{"type":"assistant","tools":["ListAgents"]}"#, false),
        ] {
            let mut p = Parser::new();
            p.line(line);
            assert_eq!(p.denied_tool, denied.then_some("ListAgents"), "{line}");
        }
    }

    /// hgl-ai#3730: a hook's event has the session's id too, and starts nothing.
    #[test]
    fn only_the_init_event_is_the_start() {
        let mut p = Parser::new();
        p.line(r#"{"type":"system","subtype":"hook_started","session_id":"s"}"#);
        assert_eq!((p.session_id(), p.init), (Some("s"), false));
        p.line(r#"{"type":"system","subtype":"init","session_id":"s"}"#);
        assert!(p.init);
    }

    #[test]
    fn quota_refusals() {
        let p = parse(CLAUDE_QUOTA, false, "");
        assert!(p.quota);
        assert!(!p.success(false) && !p.refused);
        assert!(p.session_id.is_some());
        assert!(p.error.is_some());
        // Added: the rejected rate limit's reset (`resetsAt` 1796364000).
        assert_eq!(p.resets.as_deref(), Some("20261204T060000Z"));
        // A rate-limit warning on a turn that then succeeded is not a refusal.
        let warned = format!(
            "{}\n{CLAUDE_OK}",
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected"}}"#
        );
        let p = parse(&warned, true, "");
        assert!(!p.quota && p.resets.is_none());
    }

    /// hgl-ai#1023: a network error and a rejected rate limit are passing causes the rule
    /// table may retry; only a failed turn classifies one, and unlisted wording does not.
    #[test]
    fn passing_causes_are_read_only_from_a_failed_turn() {
        let limited = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected"}}"#;
        let p = parse(limited, false, "");
        assert!(p.rate_limit && p.quota, "{p:?}");
        assert!(!parse(CLAUDE_OK, true, "").rate_limit);
        let p = parse("", false, "error: could not resolve host: example.invalid");
        assert!(p.network, "{p:?}");
        assert!(!parse("", false, "fatal: unable to open file").network);
    }

    /// Carbon's false positives (hgl-ai PR 1): "429" or "quota" in ordinary failures.
    #[test]
    fn ordinary_failures_that_mention_429_or_quota_are_not_quota() {
        let p = parse(
            CLAUDE_CRASH,
            false,
            "thread 'main' panicked at src/lib.rs:429:5\nquota.rs: test failed; commit 8a5c429f",
        );
        assert!(!p.quota, "{p:?}");
        assert!(p.error.is_some());
        // Added: a turn that failed after some work is not a refusal.
        assert!(p.activity && !p.refused, "{p:?}");
    }

    /// #3020: the CLI's shapes of a refusal and of a failure part way through.
    #[test]
    fn only_an_error_before_any_work_is_a_refusal() {
        let said = |model: &str| {
            format!(r#"{{"type":"assistant","message":{{"model":"{model}","content":[]}}}}"#)
        };
        let refusal = r#"{"type":"result","is_error":true,"result":"API Error: 400 refused"}"#;
        let p = parse(&format!("{}\n{refusal}", said("<synthetic>")), false, "");
        assert!(p.refused && !p.activity, "{p:?}");
        let failed = r#"{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["ENOSPC: no space left on device","second"]}"#;
        let p = parse(&format!("{}\n{failed}", said("claude-opus-5-5")), false, "");
        assert!(!p.refused && p.activity, "{p:?}");
        assert_eq!(
            p.error.as_deref(),
            Some("ENOSPC: no space left on device; second")
        );
    }

    #[test]
    fn plain_failures_are_not_quota() {
        let crash = r#"{"type":"result","subtype":"error_during_execution","is_error":true,"session_id":"s"}"#;
        let p = parse(crash, false, "panic: index out of range");
        assert!(!p.quota && !p.success(false));
        // No result at all: no refusal, a crash (`ended`) tells it.
        let p = parse("", false, "segmentation fault");
        assert!(!p.refused && !p.quota && p.result_ok.is_none());
    }

    #[test]
    fn the_version_is_read_from_the_system_line() {
        let mut p = Parser::new();
        CLAUDE_QUOTA.lines().for_each(|l| p.line(l));
        assert_eq!(p.version.as_deref(), Some("2.1.332"));

        let mut oversized = Parser::new();
        let mut line = String::from(r#"{"type":"system","claude_code_version":""#);
        line.push_str(&"v".repeat(MAX_VERSION + 1));
        line.push_str(r#""}"#);
        oversized.line(&line);
        assert_eq!(oversized.version, None);
    }

    /// Review r28 5: empty strings are no session and no version, and a reset outside a
    /// four-digit year (an epoch in milliseconds) is none.
    #[test]
    fn empty_strings_and_a_reset_out_of_range_are_none() {
        let mut p = Parser::new();
        p.line(r#"{"type":"system","session_id":"","claude_code_version":""}"#);
        assert_eq!((p.session_id(), p.version.as_deref()), (None, None));
        p.line(r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1796364000000}}"#);
        p.line(r#"{"type":"result","is_error":true,"result":"usage limit reached"}"#);
        let parsed = p.finish(false, "");
        assert!(parsed.quota);
        assert_eq!(parsed.resets, None);
        assert!(parsed.session_id.is_none());
    }
}
