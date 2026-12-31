//! The `codex` arm of v2's `Parser` (`crates/seats/src/adapter.rs`): what Codex's
//! `exec --json` says about the session, success and quota refusals.

use serde_json::Value;

use hgl_ai_kit::adaptor::turn::{Parsed, is_network, is_quota, is_rate_limit, str_at};

#[derive(Debug, Default)]
pub struct Parser {
    p: Parsed,
    answered: bool,
    quota_hint: bool,
    rate_limit_hint: bool,
    /// The last structured error is the provider's content refusal.
    content_refusal: Option<&'static str>,
}

/// Fixed provider messages that can be reported verbatim. In particular,
/// mentioning a limit in these refusals does not mean it was reached.
pub(super) fn policy_message(msg: &str) -> Option<&'static str> {
    const MESSAGES: [&str; 3] = [
        "Request blocked by policy.",
        "Request blocked by policy. This does not count toward your usage limit.",
        "Request blocked by policy, not by a rate limit.",
    ];
    MESSAGES.into_iter().find(|&known| known == msg)
}

/// Whether a structured error is the provider's refusal of the content: by its code where
/// the stream gives one, else by its wording. codex-cli gives only the message today.
/// `invalid_prompt` also stands for malformed requests, so there the wording decides.
fn content_refusal(code: Option<&str>, msg: &str) -> Option<&'static str> {
    const CYBER: &str = "This content was flagged for possible cybersecurity risk.";
    const BIO: &str = "This content was flagged for possible biological risk.";
    const MISALIGNMENT: &str = "Request blocked due to a misalignment policy violation.";
    const POLICY: &str = "Request blocked by content policy.";
    match code {
        Some("cyber_policy") => Some(CYBER),
        Some("bio_policy") => Some(BIO),
        Some("misalignment_policy_violation") => Some(MISALIGNMENT),
        Some("content_policy_violation") => Some(POLICY),
        None | Some("invalid_prompt") => {
            if let Some(reason) = policy_message(msg) {
                return Some(reason);
            }
            let t = msg.to_lowercase();
            [
                ("flagged for possible cybersecurity risk", CYBER),
                ("flagged for possible biological risk", BIO),
                ("prompt was flagged as potentially violating", POLICY),
                (
                    "blocked due to a misalignment policy violation",
                    MISALIGNMENT,
                ),
            ]
            .into_iter()
            .find_map(|(pattern, reason)| t.contains(pattern).then_some(reason))
        }
        Some(_) => None,
    }
}

impl Parser {
    pub fn new() -> Self {
        Self::default()
    }

    /// The session id seen so far.
    pub fn session_id(&self) -> Option<&str> {
        self.p.session_id.as_deref()
    }

    pub fn answered(&self) -> bool {
        self.answered
    }

    pub fn refusal_reason(&self) -> Option<&'static str> {
        self.content_refusal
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
            Some("item.completed") if v["item"]["type"] == "agent_message" => {
                self.answered = true;
            }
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
                let code = v.pointer("/error/code").and_then(Value::as_str);
                self.error(code, msg);
            }
            Some("error") => {
                let msg = str_at(v, "message").unwrap_or("error");
                self.error(str_at(v, "code"), msg);
            }
            _ => {}
        }
    }
    fn error(&mut self, code: Option<&str>, msg: &str) {
        self.content_refusal = content_refusal(code, msg);
        // A content refusal that mentions a limit does not say that one is spent.
        if self.content_refusal.is_none() {
            let rate_limit = is_rate_limit(msg);
            self.quota_hint |= rate_limit || is_quota(msg);
            self.rate_limit_hint |= rate_limit;
        }
        self.p.error = Some(msg.to_owned());
    }

    /// The verdict once the process ended (`exited_ok`: exit status 0). A quota refusal is
    /// known from the runtime's error protocol.
    pub fn finish(mut self, exited_ok: bool, stderr_tail: &str) -> Parsed {
        let success = exited_ok && self.p.result_ok == Some(true);
        if !success && self.content_refusal.is_some() && self.p.result_ok == Some(false) {
            // The provider refused the content, before or after work. That is the turn's
            // cause: a limit or network error that it got past earlier is not.
            self.p.refused = true;
        } else if !success {
            // A network error is a passing cause a written rule may retry; it is read
            // from the structured error and the CLI's own last lines only (hgl-ai#1023).
            self.p.network =
                is_network(self.p.error.as_deref().unwrap_or("")) || is_network(stderr_tail);
            self.p.quota = self.quota_hint;
            self.p.rate_limit = self.rate_limit_hint;
            // Any other structured rejection is a refusal only before work began. A
            // stream that failed after reporting work is a crash.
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
    const CODEX_REFUSAL: &str = include_str!("../../fixtures/codex-refusal.synthetic.jsonl");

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
    fn a_content_refusal_after_work_is_refused_with_its_message() {
        let p = parse(CODEX_REFUSAL, false, "");
        assert!(p.activity && p.refused, "{p:?}");
        assert!(!p.success(false) && !p.quota && !p.rate_limit && !p.network);
        assert_eq!(
            p.error.as_deref(),
            Some("This content was flagged for possible cybersecurity risk.")
        );
    }

    /// A turn that did work and then failed with this `error`.
    fn failed_after_work(error: Value) -> Parsed {
        let item = r#"{"type":"item.completed","item":{"type":"agent_message","text":"x"}}"#;
        let failed = serde_json::json!({"type": "turn.failed", "error": error});
        parse(&format!("{item}\n{failed}"), false, "")
    }

    #[test]
    fn the_providers_code_decides_before_the_wording() {
        let flagged = "This content was flagged for possible biological risk.";
        for (code, message, refused) in [
            ("cyber_policy", "Request declined.", true),
            ("server_error", flagged, false),
            ("invalid_prompt", flagged, true),
            ("invalid_prompt", "Invalid request.", false),
        ] {
            let p = failed_after_work(serde_json::json!({"code": code, "message": message}));
            assert_eq!(p.refused, refused, "{code}: {p:?}");
            assert_eq!(p.error.as_deref(), Some(message));
        }
    }

    #[test]
    fn a_content_refusal_that_mentions_a_limit_is_no_limit() {
        for error in [
            r#"{"code":"cyber_policy","message":"Request blocked by policy. This does not count toward your usage limit."}"#,
            r#"{"code":"cyber_policy","message":"Request blocked by policy, not by a rate limit."}"#,
            r#"{"message":"Request blocked by policy. This does not count toward your usage limit."}"#,
            r#"{"message":"Request blocked by policy, not by a rate limit."}"#,
            r#"{"message":"This content was flagged for possible cybersecurity risk. This does not count toward your usage limit."}"#,
        ] {
            let mut parser = Parser::new();
            parser.line(r#"{"type":"item.completed","item":{"type":"agent_message","text":"x"}}"#);
            parser.line(&format!(r#"{{"type":"turn.failed","error":{error}}}"#));
            assert!(parser.limit().is_none(), "{error}");
            let p = parser.finish(false, "");
            assert!(p.refused && !p.quota && !p.rate_limit, "{p:?}");
        }
        let p = failed_after_work(
            serde_json::json!({"code": "rate_limit_exceeded", "message": "Rate limit reached."}),
        );
        assert!(p.quota && p.rate_limit && !p.refused, "{p:?}");
    }

    #[test]
    fn other_failures_after_work_are_not_refused() {
        for message in [
            "model unavailable",
            "stream disconnected before completion",
            "Account flagged for possible fraud",
            "Account flagged as potentially violating our terms",
        ] {
            let p = failed_after_work(serde_json::json!({"message": message}));
            assert!(!p.refused && !p.quota, "{p:?}");
        }
        let p = failed_after_work(serde_json::json!({"message": "You've hit your usage limit."}));
        assert!(p.quota && !p.refused, "{p:?}");
        // The refusal's words in the work itself say nothing about the turn.
        let item = r#"{"type":"item.completed","item":{"type":"agent_message","text":"This content was flagged for possible cybersecurity risk"}}"#;
        let failed = r#"{"type":"turn.failed","error":{"message":"stream disconnected"}}"#;
        assert!(!parse(&format!("{item}\n{failed}"), false, "").refused);
    }

    #[test]
    fn only_the_last_error_of_a_failed_turn_makes_a_content_refusal() {
        let limited = r#"{"type":"error","message":"too many requests"}"#;
        let p = parse(
            &format!("{limited}\n{CODEX_REFUSAL}"),
            false,
            "connection reset",
        );
        assert!(
            p.refused && !p.quota && !p.rate_limit && !p.network,
            "{p:?}"
        );
        let refusal = r#"{"type":"error","message":"This content was flagged for possible cybersecurity risk."}"#;
        assert!(!parse(&format!("{refusal}\n{CODEX_CRASH}"), false, "").refused);
        assert!(!parse(&format!("{refusal}\n{CODEX_OK}"), true, "").refused);
        assert!(!parse(refusal, false, "").refused, "no turn.failed");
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
