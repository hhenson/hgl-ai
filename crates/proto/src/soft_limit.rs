//! Controller answers to a running turn's soft-limit warning (hgl-ai#1670).

use serde::{Deserialize, Serialize};

use crate::{EVENT_ID_MAX, ProtoError};

pub const SOFT_LIMIT_ANSWER_VERSION: u32 = 1;
pub const SOFT_LIMIT_ANSWER_MARKER: &str = "soft-limit-answer:";
pub const SOFT_LIMIT_REASON_MAX: usize = 512;
const TURN_ID_MAX: usize = 256;

/// An authenticated controller's decision about one warning of one exact turn. The note's
/// durable body is also the decision record, including its reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SoftLimitAnswer {
    pub v: u32,
    pub turn: String,
    pub warning: String,
    pub decision: SoftLimitDecision,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "kebab-case", deny_unknown_fields)]
pub enum SoftLimitDecision {
    /// Set the next soft deadline this many seconds after the answer is applied.
    GoOn {
        after_secs: u64,
    },
    End {},
}

impl SoftLimitAnswer {
    /// Recognize control traffic before trying to decode it. In particular, malformed JSON,
    /// a missing field and an unknown action must never become an ordinary agent turn.
    pub fn is_envelope(body: &str) -> bool {
        body.trim_start().starts_with(SOFT_LIMIT_ANSWER_MARKER)
    }

    pub fn parse(body: &str) -> Result<Self, ProtoError> {
        let json = body
            .trim_start()
            .strip_prefix(SOFT_LIMIT_ANSWER_MARKER)
            .ok_or_else(|| ProtoError::Note("soft-limit answer marker is missing".into()))?;
        let answer: Self = serde_json::from_str(json.trim())
            .map_err(|e| ProtoError::Note(format!("soft-limit answer: {e}")))?;
        answer.check()?;
        Ok(answer)
    }

    pub fn check(&self) -> Result<(), ProtoError> {
        if self.v != SOFT_LIMIT_ANSWER_VERSION {
            return Err(ProtoError::Note(format!(
                "unsupported soft-limit answer version {}",
                self.v
            )));
        }
        let turn_ok = (1..=TURN_ID_MAX).contains(&self.turn.len())
            && self
                .turn
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-_@".contains(&b));
        if !turn_ok {
            return Err(ProtoError::Note(
                "soft-limit answer turn: 1 to 256 letters, digits or .-_@".into(),
            ));
        }
        let warning_ok = self.warning.starts_with("soft-limit-")
            && self.warning.len() <= EVENT_ID_MAX
            && self
                .warning
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
        if !warning_ok {
            return Err(ProtoError::Note(
                "soft-limit answer warning is not a soft-limit event id".into(),
            ));
        }
        if matches!(self.decision, SoftLimitDecision::GoOn { after_secs: 0 }) {
            return Err(ProtoError::Note(
                "a go-on soft-limit answer needs after_secs greater than zero".into(),
            ));
        }
        if self.reason.trim().is_empty()
            || self.reason.len() > SOFT_LIMIT_REASON_MAX
            || self.reason.contains('\0')
        {
            return Err(ProtoError::Note(format!(
                "soft-limit answer reason: 1 to {SOFT_LIMIT_REASON_MAX} bytes without NUL"
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefixed(json: &str) -> String {
        format!("{SOFT_LIMIT_ANSWER_MARKER}\n{json}")
    }

    #[test]
    fn answers_round_trip_and_reject_empty_or_unbounded_decisions() {
        for decision in [
            SoftLimitDecision::GoOn { after_secs: 1200 },
            SoftLimitDecision::End {},
        ] {
            let answer = SoftLimitAnswer {
                v: SOFT_LIMIT_ANSWER_VERSION,
                turn: "20261211T000000Z-host-w1-1-1".into(),
                warning: "soft-limit-abc123".into(),
                decision,
                reason: "making progress".into(),
            };
            let wire = prefixed(&serde_json::to_string(&answer).unwrap());
            assert_eq!(SoftLimitAnswer::parse(&wire).unwrap(), answer);
        }
        let mut bad = SoftLimitAnswer::parse(&prefixed(
            r#"{"v":1,"turn":"turn-1","warning":"soft-limit-a","decision":{"action":"go-on","after_secs":0},"reason":"bad"}"#,
        ))
        .unwrap_err();
        assert!(bad.to_string().contains("greater than zero"));
        bad = SoftLimitAnswer::parse(&prefixed(
            r#"{"v":1,"turn":"turn-1","warning":"soft-limit-a","decision":{"action":"end"},"reason":" "}"#,
        ))
        .unwrap_err();
        assert!(bad.to_string().contains("reason"));
        assert!(
            SoftLimitAnswer::parse(&prefixed(
                r#"{"v":1,"turn":"turn-1","warning":"soft-limit-a","decision":{"action":"end"},"reason":"x","extra":true}"#,
            ))
            .is_err()
        );
        assert!(
            SoftLimitAnswer::parse(&prefixed(
                r#"{"v":1,"turn":"turn-1","warning":"soft-limit-a","decision":{"action":"end","after_secs":1},"reason":"bad"}"#,
            ))
            .is_err(),
            "end accepts no action-specific fields"
        );
        assert!(SoftLimitAnswer::is_envelope(&prefixed("{not json")));
        assert!(SoftLimitAnswer::parse(&prefixed("{not json")).is_err());
        assert!(!SoftLimitAnswer::is_envelope(r#"{"v":1,"turn":"turn-1"}"#));
    }
}
