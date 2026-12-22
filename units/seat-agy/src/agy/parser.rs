//! Agy stream-json and the typed exit diagnostic of v2 adapter.rs.
use hgl_ai_kit::adaptor::turn::{Parsed, is_network, is_quota, is_rate_limit, str_at};
use serde_json::Value;
#[derive(Debug, Default)]
pub struct Parser {
    p: Parsed,
    quota_hint: bool,
    refusal_hint: bool,
    rate_limit_hint: bool,
    /// Added (cmd.seat.run.v1 `resets`): the reset of the last rejected rate limit.
    resets_hint: Option<String>,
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

    /// Added (cmd.seat.run.v1 `limit`): the fields of a limit line, once a failed result
    /// has confirmed that the allowance is spent or a rate limit holds. The CLI can still
    /// recover from an error event.
    pub fn limit(&self) -> Option<serde_json::Map<String, Value>> {
        if self.p.result_ok != Some(false) || !self.quota_hint && !self.rate_limit_hint {
            return None;
        }
        Some(limit_line(
            self.quota_hint,
            self.rate_limit_hint,
            self.resets_hint.as_deref(),
        ))
    }

    pub fn line(&mut self, line: &str) {
        let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
            self.p.activity = true;
            return;
        };

        self.p.activity |= !matches!(str_at(&v, "event"), Some("init" | "error" | "result"));
        self.agy(&v);
    }

    fn agy(&mut self, v: &Value) {
        if let Some(id) = str_at(v, "conversation_id").filter(|id| super::session::id_ok(id)) {
            self.p.session_id = Some(id.to_string());
        }
        match str_at(v, "event") {
            Some("result") => {
                let r = v.get("result").unwrap_or(&Value::Null);
                if let Some(id) =
                    str_at(r, "conversation_id").filter(|id| super::session::id_ok(id))
                {
                    self.p.session_id = Some(id.to_string());
                }
                self.p.input_tokens = r["usage"]["input_tokens"].as_u64();
                self.p.output_tokens = r["usage"]["output_tokens"].as_u64();
                self.resets_hint = str_at(r, "resets_at")
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .map(|t| hgl_ai_kit::clock::utc_stamp(t.to_utc()));
                let ok = str_at(r, "status") == Some("SUCCESS");
                self.p.result_ok = Some(ok);
                if ok {
                    // The CLI recovered from what earlier error events said.
                    self.p.error = None;
                    self.quota_hint = false;
                    self.rate_limit_hint = false;
                    self.refusal_hint = false;
                    self.resets_hint = None;
                } else {
                    self.refusal_hint |= str_at(r, "status").is_some_and(refusal);
                    let msg = ["error", "message", "status"]
                        .iter()
                        .find_map(|k| str_at(r, k))
                        .unwrap_or("error result");
                    self.set_error(msg);
                    // Never the response: the model wrote it. An error can be an object.
                    for k in ["error", "message", "status"] {
                        match &r[k] {
                            Value::Null => {}
                            Value::String(s) => self.limits(s),
                            v => self.limits(&v.to_string()),
                        }
                    }
                }
            }
            Some("error") => {
                self.refusal_hint |= str_at(v, "status").is_some_and(refusal);
                let msg = ["message", "error"]
                    .iter()
                    .find_map(|k| str_at(v, k))
                    .unwrap_or("error");
                self.error(msg);
            }
            _ => {}
        }
    }

    fn error(&mut self, msg: &str) {
        self.limits(msg);
        self.set_error(msg);
    }

    /// Read an error's wording for a spent allowance or a rate limit.
    fn limits(&mut self, msg: &str) {
        if is_quota(msg) {
            self.quota_hint = true;
        }
        if is_rate_limit(msg) {
            self.quota_hint = true;
            self.rate_limit_hint = true;
        }
    }

    /// Record the message without reading it for quota wording.
    fn set_error(&mut self, msg: &str) {
        self.p.error = Some(super::run_error(msg));
    }

    pub fn finish(mut self, exited_ok: bool, stderr_tail: &str) -> Parsed {
        if !self.p.success(exited_ok) {
            self.p.network =
                is_network(self.p.error.as_deref().unwrap_or("")) || is_network(stderr_tail);
            if let Some(error) = agy_typed_error(stderr_tail) {
                self.quota_hint |= error.quota;
                self.refusal_hint |= error.refused;
                if self.p.error.is_none()
                    && let Some(msg) = error.message
                {
                    self.set_error(&msg);
                }
            }
            self.p.quota = self.quota_hint;
            self.p.rate_limit = self.rate_limit_hint;
            if self.p.quota {
                self.p.resets = self.resets_hint;
            }
            self.p.refused = !self.p.quota
                && !self.p.network
                && (self.refusal_hint || self.p.error.as_deref().is_some_and(refusal));
        }
        self.p
    }
}

/// The limit line of cmd.seat.run.v1, from the stream or the whole run.
pub(super) fn limit_line(
    quota: bool,
    rate_limit: bool,
    resets: Option<&str>,
) -> serde_json::Map<String, Value> {
    let mut m = serde_json::Map::new();
    m.insert("line".into(), "limit".into());
    m.insert("quota".into(), quota.into());
    m.insert("rate_limit".into(), rate_limit.into());
    if let Some(r) = resets {
        m.insert("resets".into(), r.into());
    }
    m
}

fn refusal(msg: &str) -> bool {
    matches!(
        msg.split(':').next().unwrap_or("").trim(),
        "PERMISSION_DENIED" | "UNAUTHENTICATED" | "REFUSED" | "SAFETY" | "POLICY_VIOLATION"
    )
}

/// What agy's typed exit diagnostic says: the last `AGY_ERROR: {json}` line of its stderr.
struct AgyError {
    quota: bool,
    refused: bool,
    message: Option<String>,
}

/// A refusal is a `RESOURCE_EXHAUSTED` status or HTTP 429 in the typed fields; the
/// free-text `short_error` alone never makes one.
fn agy_typed_error(stderr: &str) -> Option<AgyError> {
    let v: Value = stderr
        .lines()
        .rev()
        .find_map(|l| l.trim().strip_prefix("AGY_ERROR:"))
        .and_then(|json| serde_json::from_str(json.trim()).ok())?;
    let quota = str_at(&v, "status").is_some_and(|s| s.eq_ignore_ascii_case("RESOURCE_EXHAUSTED"))
        || (str_at(&v, "code_kind") == Some("http") && v["error_code"].as_u64() == Some(429));
    Some(AgyError {
        quota,
        refused: str_at(&v, "status").is_some_and(refusal)
            || (str_at(&v, "code_kind") == Some("http")
                && matches!(v["error_code"].as_u64(), Some(401 | 403))),
        message: str_at(&v, "short_error").map(str::to_string),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    const AGY_OK: &str = include_str!("../../fixtures/agy-ok.jsonl");
    const AGY_QUOTA: &str = include_str!("../../fixtures/agy-quota.synthetic.jsonl");
    const AGY_CRASH: &str = include_str!("../../fixtures/agy-crash.synthetic.jsonl");
    /// A real agy refusal of a Claude model (2 Dec 2026), trimmed, ids and paths replaced.
    const AGY_THIRD_PARTY: &str = include_str!("../../fixtures/agy-third-party-quota.jsonl");
    const AGY_THIRD_PARTY_ERR: &str = include_str!("../../fixtures/agy-third-party-quota.stderr");

    fn parse(text: &str, exited_ok: bool, stderr: &str) -> Parsed {
        let mut p = Parser::new();
        text.lines().for_each(|l| p.line(l));
        p.finish(exited_ok, stderr)
    }

    #[test]
    fn real_successes() {
        let a = parse(AGY_OK, true, "");
        assert_eq!(
            a.session_id.as_deref(),
            Some("00000000-0000-4000-8000-000000000003")
        );
        assert!(a.success(true) && !a.quota);
        assert!(!a.success(false), "a non-zero exit is never a success");
    }

    #[test]
    fn quota_refusals() {
        let p = parse(AGY_QUOTA, false, "");
        assert!(p.quota && !p.success(false) && p.session_id.is_some() && p.error.is_some());
        assert!(!parse("", false, "ERROR: You've hit your usage limit.").quota);
    }

    /// hgl-ai#1084: agy's "Third-party quota reached" (exit 3) is a spent allowance,
    /// known from the result alone, from the typed `AGY_ERROR` line alone, or from both.
    #[test]
    fn agy_third_party_quota_is_a_refusal() {
        let both = parse(AGY_THIRD_PARTY, false, AGY_THIRD_PARTY_ERR);
        assert!(both.quota && !both.success(false), "{both:?}");
        assert!(
            both.error
                .as_deref()
                .is_some_and(|e| e.starts_with("Third-party quota reached")),
            "{both:?}"
        );
        assert!(parse(AGY_THIRD_PARTY, false, "").quota);
        // The stream cut before its result: the typed diagnostic still names the refusal.
        let head: String = AGY_THIRD_PARTY
            .lines()
            .take(3)
            .collect::<Vec<_>>()
            .join("\n");
        let cut = parse(&head, false, AGY_THIRD_PARTY_ERR);
        assert!(cut.quota, "{cut:?}");
        assert!(
            cut.error
                .as_deref()
                .is_some_and(|e| e.starts_with("RESOURCE_EXHAUSTED (code 429)")),
            "{cut:?}"
        );
        // Only the typed fields count, and only for agy.
        let typed = |status: &str, code: u64| {
            format!(
                r#"AGY_ERROR: {{"short_error":"quota.rs: 429 passed","status":"{status}","error_code":{code},"code_kind":"http"}}"#
            )
        };
        assert!(!parse(AGY_CRASH, false, &typed("INTERNAL", 500)).quota);
        assert!(parse(AGY_CRASH, false, &typed("INTERNAL", 429)).quota);
        assert!(parse("", false, &typed("RESOURCE_EXHAUSTED", 0)).quota);
        // No result: the typed message is the error, and its wording decides nothing.
        let worded = r#"AGY_ERROR: {"short_error":"upstream: rate limit exceeded","status":"INTERNAL","error_code":500,"code_kind":"http"}"#;
        let p = parse(&head, false, worded);
        assert!(!p.quota, "{p:?}");
        assert_eq!(p.error.as_deref(), Some("upstream: rate limit exceeded"));
        assert!(!parse("", false, "AGY_ERROR: not json").quota);
        // A turn that succeeded is never a refusal, whatever stderr says.
        assert!(!parse(AGY_OK, true, AGY_THIRD_PARTY_ERR).quota);
    }

    #[test]
    fn ordinary_failures_that_mention_429_or_quota_are_not_quota() {
        let p = parse(
            AGY_CRASH,
            false,
            "thread 'main' panicked at src/lib.rs:429:5\nquota.rs: test failed; commit 8a5c429f",
        );
        assert!(!p.quota && !p.refused && p.error.is_some());
        assert!(!is_quota("commit 8a5c429f failed"));
        assert!(!is_quota("thread 'main' panicked at src/lib.rs:429:5"));
        assert!(!is_quota("disk quota.rs check failed"));
        assert!(is_quota("RESOURCE_EXHAUSTED: Quota exceeded for model"));
        assert!(is_quota(
            "You exceeded your current quota, please check your plan"
        ));
    }

    #[test]
    fn a_typed_refusal_is_neither_a_crash_nor_quota() {
        let p = parse(
            r#"{"event":"result","result":{"status":"PERMISSION_DENIED","error":"unsupported model"}}"#,
            false,
            "",
        );
        assert!(p.refused && !p.quota);
        let diagnostic = r#"AGY_ERROR: {"status":"UNAUTHENTICATED","short_error":"expired"}"#;
        assert!(parse("", false, diagnostic).refused);
        assert!(!parse(AGY_OK, true, diagnostic).refused);
    }

    /// #2805: the response is the model's text, whatever it quotes.
    #[test]
    fn only_the_error_fields_of_a_result_are_read_for_quota() {
        let result = |fields: &str| {
            let line = format!(
                r#"{{"event":"result","result":{{"response":"RESOURCE_EXHAUSTED: rate limit, quota exceeded",{fields}}}}}"#
            );
            parse(&line, false, "")
        };
        let p = result(r#""status":"ERROR","error":"tool crashed""#);
        assert!(!p.quota && !p.rate_limit, "{p:?}");
        assert_eq!(p.error.as_deref(), Some("tool crashed"));
        for fields in [
            r#""status":"RESOURCE_EXHAUSTED","error":"try later""#,
            r#""status":"ERROR","error":"failed","message":"quota exceeded""#,
            r#""status":"ERROR","error":{"status":"RESOURCE_EXHAUSTED","code":8}"#,
        ] {
            let p = result(fields);
            assert!(p.quota && !p.rate_limit, "{fields}: {p:?}");
        }
        let p = result(r#""status":"ERROR","error":"rate limit exceeded""#);
        assert!(p.quota && p.rate_limit, "{p:?}");
    }

    /// #2805: a later SUCCESS ends what an error event said.
    #[test]
    fn a_recovered_turn_keeps_no_error_or_limit() {
        let mut p = Parser::new();
        p.line(r#"{"event":"error","message":"rate limit exceeded","status":"PERMISSION_DENIED"}"#);
        assert_eq!(p.limit(), None, "not confirmed");
        p.line(r#"{"event":"result","result":{"status":"SUCCESS","response":"OK","resets_at":"2026-12-03T13:55:17Z"}}"#);
        assert_eq!(p.limit(), None);
        let clean = |p: &Parsed| {
            assert!(
                !p.quota && !p.rate_limit && !p.refused && !p.network,
                "{p:?}"
            );
            assert_eq!((&p.error, &p.resets), (&None, &None));
        };
        let text = r#"{"event":"error","message":"rate limit exceeded","status":"PERMISSION_DENIED"}
{"event":"result","result":{"status":"SUCCESS","response":"OK"}}"#;
        let ok = p.finish(true, "");
        assert!(ok.success(true));
        clean(&ok);
        // A crash after it is only a crash.
        clean(&parse(text, false, "panicked"));
    }

    #[test]
    fn plain_failures_are_not_quota() {
        assert!(!parse("", true, "").success(true));
    }

    #[test]
    fn passing_causes_are_read_only_from_a_failed_turn() {
        assert!(parse("", false, "error: could not resolve host: example.invalid").network);
        assert!(
            !parse(
                AGY_OK,
                true,
                "error: could not resolve host: example.invalid"
            )
            .network
        );
        assert!(
            parse(
                r#"{"event":"error","message":"rate limit exceeded"}"#,
                false,
                ""
            )
            .rate_limit
        );
    }
}
