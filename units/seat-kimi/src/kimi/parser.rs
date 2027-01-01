//! Kimi Code CLI print-mode stream parser: moved from v2
//! `crates/seats/src/adapter/kimi.rs` (`event`, `finish`) and `adapter.rs`
//! (`Parser` Kimi arm).

use hgl_ai_kit::adaptor::turn::{Parsed, is_network, str_at};
use serde_json::{Map, Value};

#[derive(Debug, Default)]
pub struct Parser {
    p: Parsed,
    stream_version: Option<String>,
}

impl Parser {
    pub fn new() -> Self {
        Self::default()
    }

    /// The session id seen so far.
    pub fn session_id(&self) -> Option<&str> {
        self.p.session_id.as_deref()
    }

    /// The CLI version seen in `system.version`, if any.
    pub fn stream_version(&self) -> Option<&str> {
        self.stream_version.as_deref()
    }

    /// The tokens seen on the stream, if any.
    pub fn tokens(&self) -> Option<(Option<u64>, Option<u64>)> {
        (self.p.input_tokens.is_some() || self.p.output_tokens.is_some())
            .then_some((self.p.input_tokens, self.p.output_tokens))
    }

    pub fn line(&mut self, line: &str) {
        let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
            self.p.activity = true;
            return;
        };
        event(&v, &mut self.p, &mut self.stream_version);
    }

    pub fn finish(mut self, exited_ok: bool, stderr_tail: &str) -> Parsed {
        let success = self.p.success(exited_ok);
        if !success {
            self.p.network =
                is_network(self.p.error.as_deref().unwrap_or("")) || is_network(stderr_tail);
        }
        finish(&mut self.p, exited_ok, stderr_tail);
        self.p.rate_limit &= !success;
        self.p.refused &= !success && !self.p.quota && !self.p.network;
        self.p
    }
}

fn is_refusal_code(code: Option<&str>) -> bool {
    matches!(
        code,
        Some(
            "provider.auth"
                | "provider.authentication"
                | "provider.permission_denied"
                | "provider.refused"
                | "provider.policy"
                | "provider.invalid_model"
                | "auth.unauthorized"
                | "auth.unauthenticated"
                // The codes of 2.8.1 (`packages/agent-core-v2/src/errors.ts`).
                | "provider.auth_error"
                | "provider.filtered"
                | "provider.not_found"
                | "auth.login_required"
                | "auth.provisioning_required"
                | "auth.token_missing"
                | "auth.token_unauthorized"
                | "auth.model_not_resolved"
        )
    )
}

/// Terminal errors that the CLI (2.8.1) prints without their code.
const REFUSALS: [&str; 5] = [
    "Provider safety policy blocked the response.",
    "No model configured.",
    "Run /login to authenticate",
    "was rejected; re-login required",
    "has no refresh_token; re-login required",
];

/// The code of a terminal error, `<code>: <message>`, where it has one.
fn code_of(error: &str) -> Option<&str> {
    let code = error.split(':').next().map(str::trim)?;
    (code.contains('.') && !code.contains(char::is_whitespace)).then_some(code)
}

pub(crate) fn event(v: &Value, p: &mut Parsed, stream_version: &mut Option<String>) {
    match (str_at(v, "role"), str_at(v, "type")) {
        (Some("meta"), Some("system.version")) => {
            if let Some(ver) = str_at(v, "version").filter(|s| !s.trim().is_empty()) {
                *stream_version = Some(ver.to_owned());
            }
        }
        // The CLI goes on. How the turn ended is what it says last.
        (Some("meta"), Some("turn.step.retrying")) => {}
        (Some("meta"), Some("session.resume_hint")) => {
            if let Some(id) = str_at(v, "session_id").filter(|id| super::session::id_ok(id)) {
                p.session_id = Some(id.to_owned());
                if p.result_ok.is_none() {
                    p.result_ok = Some(true);
                }
            } else {
                p.activity = true;
            }
        }
        (None | Some("meta"), Some("error")) => {
            p.result_ok = Some(false);
            let status = v["status_code"].as_u64();
            let code = str_at(v, "code");
            p.quota = code == Some("provider.rate_limit") || status == Some(429);
            p.rate_limit = p.quota;
            p.refused = !p.quota && (is_refusal_code(code) || matches!(status, Some(401 | 403)));
            // The CLI's error payloads can echo provider credentials or tool output.
            p.error = Some(
                if p.quota {
                    "Kimi quota refusal"
                } else if p.refused {
                    "Kimi turn refused"
                } else {
                    "Kimi turn failed"
                }
                .into(),
            );
        }
        _ => {
            if let Some(usage) = v.get("usage").filter(|u| u.is_object()) {
                if let Some(i) = usage["input_tokens"]
                    .as_u64()
                    .or_else(|| usage["prompt_tokens"].as_u64())
                {
                    p.input_tokens = Some(i);
                }
                if let Some(o) = usage["output_tokens"]
                    .as_u64()
                    .or_else(|| usage["completion_tokens"].as_u64())
                {
                    p.output_tokens = Some(o);
                }
            }
            p.activity = true;
        }
    }
}

pub(crate) fn finish(p: &mut Parsed, exited_ok: bool, stderr: &str) {
    if p.success(exited_ok) {
        p.quota = false;
        p.refused = false;
        return;
    }
    // Kimi prints terminal provider errors on stderr. Match the CLI's diagnostic
    // and its log trailer, never text from a retry, tool, or ordinary log line. The
    // message itself can have several lines, and comes last. What the turn did before does
    // not change why it ended, so unlike v2 this looks at no activity: a later request of a
    // turn with tools can be the one that is refused. `activity` says that on its own.
    let mut tail = stderr.lines().rev().filter(|line| !line.is_empty());
    let has_log = tail.next().is_some_and(|l| l.starts_with("See log: "));
    let diag = tail
        .find(|line| line.starts_with("error: "))
        .and_then(|line| line.strip_prefix("error: failed to run prompt: "));
    if has_log
        && p.result_ok.is_none()
        && !exited_ok
        && let Some(error) = diag
    {
        let code = code_of(error);
        if code == Some("provider.rate_limit") {
            p.quota = true;
            p.rate_limit = true;
            p.refused = false;
            p.error = Some("Kimi quota refusal".into());
        } else if matches!(
            code,
            Some("provider.connection_error" | "provider.overloaded")
        ) {
            p.network = true;
        } else if is_refusal_code(code)
            || code.is_none() && REFUSALS.iter().any(|known| error.contains(known))
        {
            p.refused = true;
            p.error = Some("Kimi turn refused".into());
        }
    }
}

/// The limit line of cmd.seat.run.v1, from the whole run.
pub(super) fn limit_line(
    quota: bool,
    rate_limit: bool,
    resets: Option<&str>,
) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("line".into(), "limit".into());
    m.insert("quota".into(), quota.into());
    m.insert("rate_limit".into(), rate_limit.into());
    if let Some(r) = resets {
        m.insert("resets".into(), r.into());
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    const OK: &str = include_str!("../../fixtures/kimi-ok.jsonl");
    const QUOTA: &str = include_str!("../../fixtures/kimi-quota.synthetic.jsonl");
    const TERMINAL: &str =
        "error: failed to run prompt: provider.rate_limit: fixture secret\nSee log: hidden\n";

    fn parse(events: &str, exited_ok: bool, stderr: &str) -> Parsed {
        let mut parser = Parser::new();
        events.lines().for_each(|line| parser.line(line));
        parser.finish(exited_ok, stderr)
    }

    #[test]
    fn kimi_print_requires_a_valid_terminal_session_hint_and_zero_exit() {
        let p = parse(OK, true, "");
        assert!(p.success(true));
        assert!(p.activity);
        assert_eq!(p.session_id.as_deref(), Some("session_fixture"));
        assert!(!parse(OK, false, "").success(false));
        assert!(!parse(QUOTA, true, "").success(true));
        for event in [
            r#"{"role":"meta","type":"session.resume_hint","session_id":"bad\nvalue"}"#,
            r#"{"role":"assistant","type":"session.resume_hint","session_id":"wrong_role"}"#,
        ] {
            assert!(!parse(event, true, "").success(true));
        }
    }

    #[test]
    fn kimi_quota_requires_a_terminal_error_and_discards_diagnostics() {
        let p = parse(QUOTA, false, TERMINAL);
        assert!(p.quota);
        assert!(!p.activity);
        assert_eq!(p.error.as_deref(), Some("Kimi quota refusal"));
        assert!(!parse(QUOTA, false, "panic at main.rs:429").quota);
        assert!(!parse(QUOTA, false, "tool says rate limit").quota);
        assert!(parse(&format!("{QUOTA}{OK}"), true, "").success(true));
        // v2 took this for no quota: the tool's output is not what says it, the CLI is.
        let tool = r#"{"role":"tool","content":"429"}"#;
        assert!(!parse(tool, false, "").quota);
        let p = parse(&format!("{QUOTA}{tool}"), false, TERMINAL);
        assert!(p.quota && p.rate_limit && p.activity);
        assert!(!parse(OK, true, TERMINAL).quota);
        let failed = parse(
            r#"{"type":"error","code":"session.occupied","message":"rate limit secret"}"#,
            false,
            "",
        );
        assert!(!failed.quota);
        assert!(!failed.refused);
        assert_eq!(failed.error.as_deref(), Some("Kimi turn failed"));
    }

    #[test]
    fn kimi_refusal_is_distinct_from_quota_and_crash() {
        let refused = parse(
            r#"{"role":"meta","type":"error","code":"provider.permission_denied","message":"secret"}"#,
            false,
            "",
        );
        assert!(refused.refused && !refused.quota && !refused.rate_limit);
        assert_eq!(refused.error.as_deref(), Some("Kimi turn refused"));

        let auth = parse(
            r#"{"type":"error","status_code":401,"message":"token expired"}"#,
            false,
            "",
        );
        assert!(auth.refused && !auth.quota);
        assert_eq!(auth.error.as_deref(), Some("Kimi turn refused"));

        let stderr_refusal = parse(
            "",
            false,
            "error: failed to run prompt: provider.auth: fixture secret\nSee log: hidden\n",
        );
        assert!(stderr_refusal.refused && !stderr_refusal.quota);
        assert_eq!(stderr_refusal.error.as_deref(), Some("Kimi turn refused"));

        // As 2.8.1 prints them: its own codes, a message of several lines, or no code.
        for refusal in [
            "provider.auth_error: 401 secret",
            "auth.token_unauthorized: secret",
            "provider.auth_error: secret\nsecond line",
            "Provider safety policy blocked the response.",
            "No token for \"kimi-code\". Run /login to authenticate.",
        ] {
            let text = format!("error: failed to run prompt: {refusal}\nSee log: hidden\n");
            let p = parse("", false, &text);
            assert!(p.refused && !p.quota && !p.network, "{refusal}");
            assert_eq!(p.error.as_deref(), Some("Kimi turn refused"));
        }
        // A later request of a turn that had done work.
        for code in ["provider.auth_error", "provider.filtered"] {
            let text = format!("error: failed to run prompt: {code}: x\nSee log: hidden\n");
            let p = parse(r#"{"role":"assistant","content":"so far"}"#, false, &text);
            assert!(p.refused && p.activity && !p.quota, "{code}");
        }
        for passing in ["provider.connection_error: x", "provider.overloaded: x"] {
            let text = format!("error: failed to run prompt: {passing}\nSee log: hidden\n");
            let p = parse("", false, &text);
            assert!(p.network && !p.refused && !p.quota, "{passing}");
        }
        let long = "error: failed to run prompt: provider.rate_limit: a\nb\nSee log: x\n";
        assert!(parse("", false, long).quota);

        let crash = parse("", false, "panic at main.rs:429\n");
        assert!(!crash.refused && !crash.quota && !crash.success(false));
        let ok_err = "error: failed to run prompt: provider.auth: x\nSee log: y\n";
        assert!(!parse(OK, true, ok_err).refused);
    }
}
