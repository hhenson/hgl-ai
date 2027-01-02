//! What a turn's output says, for every vendor: v2's `Parsed`, `is_quota`, `is_rate_limit`
//! and `is_network` (`crates/seats/src/adapter.rs`), and `TurnOutput`
//! (`crates/seats/src/lib.rs`). The vendor's arm of the parser is its own.

use serde_json::{Map, Value, json};

use super::capture::Captured;
use super::proc::{Ended, Run};

/// The adaptor's prompt allocation bound and configuration ceiling, in bytes.
pub const MAX_PROMPT: usize = 16 << 20;

/// Read a turn's prompt from `stdin`, bounded to [`MAX_PROMPT`] bytes, and refuse prompts
/// over `limit` bytes without echoing prompt bytes in the error. Does not require UTF-8;
/// callers that need UTF-8 or a character limit check the returned bytes themselves.
// new-copy: exception: hgl-ai#8745 removes seat-codex's copy in a separate change.
pub fn read_prompt(
    stdin: &mut dyn std::io::BufRead,
    vendor: &str,
    limit: usize,
) -> Result<Vec<u8>, String> {
    use std::io::Read as _;

    let limit = limit.min(MAX_PROMPT);
    let mut prompt = Vec::new();
    stdin
        .take(MAX_PROMPT as u64 + 1)
        .read_to_end(&mut prompt)
        .map_err(|e| format!("reading the prompt: {e}"))?;
    if prompt.len() > limit {
        let bound = if prompt.len() > MAX_PROMPT {
            "at least "
        } else {
            ""
        };
        return Err(format!(
            "{vendor} prompt is {bound}{} bytes, over the max_prompt limit of {limit} bytes",
            prompt.len()
        ));
    }
    Ok(prompt)
}

/// What a turn's output said.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Parsed {
    pub session_id: Option<String>,
    /// The structured result: `Some(true)` success, `Some(false)` an error result, `None` none seen.
    pub result_ok: Option<bool>,
    /// The turn was refused for quota or rate limits (only when it did not succeed).
    pub quota: bool,
    /// The refusal was a vendor rate limit, which a written rule may retry
    /// (hgl-ai#1023); only when the turn did not succeed.
    pub rate_limit: bool,
    /// The turn failed with a network error, which a written rule may retry
    /// (hgl-ai#1023); only when the turn did not succeed.
    pub network: bool,
    /// Any output beyond the known refusal protocol may represent work.
    pub activity: bool,
    pub error: Option<String>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    /// Added (cmd.seat.run.v1): the vendor refused the run, told apart from a spent
    /// allowance and a crash.
    pub refused: bool,
    /// Added (cmd.seat.run.v1): when a spent allowance or a rate limit resets, where the
    /// vendor says (`YYYYMMDDTHHMMSSZ`).
    pub resets: Option<String>,
}

impl Parsed {
    pub fn success(&self, exited_ok: bool) -> bool {
        exited_ok && self.result_ok == Some(true)
    }

    /// The fields of a line of cmd.seat.run.v1, under their names.
    pub fn fields(&self) -> Map<String, Value> {
        let mut m = Map::new();
        if let Some(id) = &self.session_id {
            m.insert("session_id".into(), id.clone().into());
        }
        m.insert("result_ok".into(), json!(self.result_ok));
        m.insert("quota".into(), self.quota.into());
        m.insert("rate_limit".into(), self.rate_limit.into());
        m.insert("network".into(), self.network.into());
        m.insert("activity".into(), self.activity.into());
        if self.refused {
            m.insert("refused".into(), true.into());
        }
        if let Some(e) = &self.error {
            m.insert("error".into(), e.clone().into());
        }
        if let Some(n) = self.input_tokens {
            m.insert("input_tokens".into(), n.into());
        }
        if let Some(n) = self.output_tokens {
            m.insert("output_tokens".into(), n.into());
        }
        if let Some(r) = &self.resets {
            m.insert("resets".into(), r.clone().into());
        }
        m
    }
}

/// A run's whole output: the process, the verdict and what was captured.
pub struct TurnOutput {
    pub run: Run,
    pub parsed: Parsed,
    pub captured: Captured,
}

impl TurnOutput {
    /// Exit 0 exactly where v2's success holds: result_ok true and exited 0.
    pub fn success(&self) -> bool {
        self.parsed.success(self.run.ended.success())
    }
}

/// The `ended` object of cmd.seat.run.v1: v2's `Ended`, as `{kind, status | why}`.
pub fn ended(e: &Ended) -> Value {
    match e {
        Ended::Exited(status) => json!({ "kind": "exited", "status": status }),
        Ended::SpawnFailed(why) => json!({ "kind": "spawn-failed", "why": why }),
        Ended::CannotStart(why) => json!({ "kind": "cannot-start", "why": why }),
    }
}

pub fn str_at<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

/// Quota and rate-limit wording of the CLIs and their providers, matched in the
/// message of a structured error only (an error event or an error result). No bare status
/// code or single word: those occur in ordinary errors.
pub fn is_quota(text: &str) -> bool {
    const PATTERNS: [&str; 13] = [
        "usage limit",
        "rate limit",
        "rate_limit",
        "quota exceeded",
        // Third-party quota reached (hgl-ai#1084).
        "quota reached",
        "exceeded your current quota",
        "insufficient_quota",
        "resource_exhausted",
        "resource exhausted",
        "too many requests",
        "hit your limit",
        "out of credits",
        "credit balance is too low",
    ];
    let t = text.to_lowercase();
    PATTERNS.iter().any(|p| t.contains(p))
}

/// Rate-limit wording: a passing cause when a written rule retries it (hgl-ai#1023),
/// matched in the message of a structured error only, like [`is_quota`].
pub fn is_rate_limit(text: &str) -> bool {
    const PATTERNS: [&str; 3] = ["rate limit", "rate_limit", "too many requests"];
    let t = text.to_lowercase();
    PATTERNS.iter().any(|p| t.contains(p))
}

/// Network-failure wording a written rule may retry (hgl-ai#1023): the CLI's structured
/// error or its own terminal lines. An ordinary error that merely mentions a network
/// path is not one.
pub fn is_network(text: &str) -> bool {
    const PATTERNS: [&str; 16] = [
        "network error",
        "network is unreachable",
        "connection reset",
        "connection refused",
        "connection timed out",
        "connection aborted",
        "connection closed",
        "socket hang up",
        "temporary failure in name resolution",
        "name or service not known",
        "could not resolve",
        "no route to host",
        "econnreset",
        "econnrefused",
        "etimedout",
        "eai_again",
    ];
    let t = text.to_lowercase();
    PATTERNS.iter().any(|p| t.contains(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// v2's `ordinary_failures_that_mention_429_or_quota_are_not_quota`, its wording half.
    #[test]
    fn ordinary_wording_is_not_quota() {
        assert!(!is_quota("commit 8a5c429f failed"));
        assert!(!is_quota("thread 'main' panicked at src/lib.rs:429:5"));
        assert!(!is_quota("disk quota.rs check failed"));
        assert!(is_quota("RESOURCE_EXHAUSTED: Quota exceeded for model"));
        assert!(is_quota(
            "You exceeded your current quota, please check your plan"
        ));
    }

    #[test]
    fn the_lines_fields_are_parseds() {
        let p = Parsed {
            session_id: Some("s".into()),
            result_ok: None,
            quota: true,
            resets: Some("20261218T190000Z".into()),
            ..Parsed::default()
        };
        let f = Value::Object(p.fields());
        assert_eq!(f["session_id"], "s");
        assert_eq!(f["result_ok"], Value::Null);
        assert_eq!(f["quota"], true);
        assert_eq!(f["resets"], "20261218T190000Z");
        assert!(f.get("refused").is_none() && f.get("error").is_none());
        assert_eq!(
            ended(&Ended::CannotStart("x".into())),
            json!({ "kind": "cannot-start", "why": "x" })
        );
    }

    #[test]
    fn read_prompt_allows_exact_limit_and_refuses_one_byte_over() {
        let mut empty = &b""[..];
        assert_eq!(read_prompt(&mut empty, "Agy", 0).unwrap(), b"");
        let mut one = &b"x"[..];
        assert_eq!(
            read_prompt(&mut one, "Agy", 0).unwrap_err(),
            "Agy prompt is 1 bytes, over the max_prompt limit of 0 bytes"
        );

        let mut exact = &b"abcd"[..];
        assert_eq!(read_prompt(&mut exact, "Agy", 4).unwrap(), b"abcd");
        let mut over = &b"abcde"[..];
        assert_eq!(
            read_prompt(&mut over, "Agy", 4).unwrap_err(),
            "Agy prompt is 5 bytes, over the max_prompt limit of 4 bytes"
        );

        let raw: &[u8] = &[0xff, 0xfe, 0x00];
        let mut raw_at = raw;
        assert_eq!(read_prompt(&mut raw_at, "Agy", 3).unwrap(), raw);
        let mut raw_over = &[0xff, 0xfe, 0x00, 0x01][..];
        assert_eq!(
            read_prompt(&mut raw_over, "Agy", 3).unwrap_err(),
            "Agy prompt is 4 bytes, over the max_prompt limit of 3 bytes"
        );
    }

    #[test]
    fn read_prompt_counts_utf8_bytes() {
        let mut at = "é".as_bytes();
        assert_eq!(read_prompt(&mut at, "Codex", 2).unwrap(), "é".as_bytes());
        let mut under = "é".as_bytes();
        assert_eq!(
            read_prompt(&mut under, "Codex", 1).unwrap_err(),
            "Codex prompt is 2 bytes, over the max_prompt limit of 1 bytes"
        );
        let mut over = "é!".as_bytes();
        assert_eq!(
            read_prompt(&mut over, "Codex", 2).unwrap_err(),
            "Codex prompt is 3 bytes, over the max_prompt limit of 2 bytes"
        );
    }

    #[test]
    fn read_prompt_uses_lower_bound_wording_above_max_prompt() {
        let mut endless = std::io::BufReader::new(std::io::repeat(b'x'));
        assert_eq!(
            read_prompt(&mut endless, "Agy", MAX_PROMPT).unwrap_err(),
            format!(
                "Agy prompt is at least {} bytes, over the max_prompt limit of {MAX_PROMPT} bytes",
                MAX_PROMPT + 1
            )
        );

        let mut endless = std::io::BufReader::new(std::io::repeat(b'x'));
        assert_eq!(
            read_prompt(&mut endless, "Codex", 10).unwrap_err(),
            format!(
                "Codex prompt is at least {} bytes, over the max_prompt limit of 10 bytes",
                MAX_PROMPT + 1
            )
        );

        let mut endless = std::io::BufReader::new(std::io::repeat(b'x'));
        assert_eq!(
            read_prompt(&mut endless, "Agy", MAX_PROMPT + 10).unwrap_err(),
            format!(
                "Agy prompt is at least {} bytes, over the max_prompt limit of {MAX_PROMPT} bytes",
                MAX_PROMPT + 1
            )
        );
    }

    #[test]
    fn read_prompt_keeps_prompt_bytes_out_of_errors_and_surfaces_io_errors() {
        let secret = "confidential-prompt-payload-xyz";
        let mut over = secret.as_bytes();
        let err = read_prompt(&mut over, "Agy", 8).unwrap_err();
        assert_eq!(
            err,
            format!(
                "Agy prompt is {} bytes, over the max_prompt limit of 8 bytes",
                secret.len()
            )
        );
        assert!(!err.contains("confidential"));
        assert!(!err.contains("payload"));

        struct BrokenReader;
        impl std::io::Read for BrokenReader {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("pipe broken"))
            }
        }
        let mut broken = std::io::BufReader::new(BrokenReader);
        assert_eq!(
            read_prompt(&mut broken, "Agy", 16).unwrap_err(),
            "reading the prompt: pipe broken"
        );
    }
}
