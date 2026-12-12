//! The rules and decisions stored in HGL_SCREEN.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{Kind, ProtoError, Role, parse_stamp};

pub mod fixed;
pub mod listing;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScreenAction {
    Close,
    Answer,
    /// Ask for a review (hgl-ai#1751). Code carries it out; the rule holds no text.
    Review,
    Sendback,
    #[serde(rename = "land-ask")]
    LandAsk,
    /// Hold the note for the main controller's next tick.
    Batch,
    /// Wake the main controller now. Old log rows carry this as `forward`.
    #[serde(alias = "forward")]
    Wake,
    Defer,
}

impl ScreenAction {
    /// The word used in rules, listings and digests.
    pub fn word(self) -> &'static str {
        match self {
            Self::Close => "close",
            Self::Answer => "answer",
            Self::Review => "review",
            Self::Sendback => "sendback",
            Self::LandAsk => "land-ask",
            Self::Batch => "batch",
            Self::Wake => "wake",
            Self::Defer => "defer",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScreenMode {
    #[default]
    Shadow,
    Act,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScreenRule {
    pub id: String,
    pub kinds: Vec<Kind>,
    pub roles: Vec<Role>,
    pub when: String,
    pub action: ScreenAction,
    #[serde(default)]
    pub reply: String,
    pub cites: String,
    #[serde(default)]
    pub mode: ScreenMode,
    pub expires: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retired_at: Option<String>,
    /// What code checks before the action (the listing prints it).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub checks: String,
    /// What is done, in a sentence.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub does: String,
    /// When the note goes to the main controller instead.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub escalate: String,
    /// The owner thread whose answer put the rule in `act`. Present exactly when
    /// the rule is in `act`; no other path sets the mode (hgl-ai#1763).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub act_thread: Option<String>,
    /// Why the rule was last moved back to `shadow`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shadow_reason: Option<String>,
}

const MAX_TEXT: usize = 1024;
const MAX_REASON: usize = 200;

impl ScreenRule {
    pub fn validate(&self) -> Result<(), ProtoError> {
        check_rule_id(&self.id)?;
        unique_nonempty(&self.kinds, "kinds")?;
        unique_nonempty(&self.roles, "roles")?;
        for (field, value) in [("when", &self.when), ("cites", &self.cites)] {
            if value.trim().is_empty() || value.contains(['\n', '\r']) {
                return Err(invalid(format!("{field} must be one nonempty line")));
            }
        }
        match self.action {
            ScreenAction::Answer if !self.reply.trim().is_empty() => {}
            ScreenAction::Close
            | ScreenAction::Review
            | ScreenAction::Sendback
            | ScreenAction::LandAsk
            | ScreenAction::Batch
                if self.reply.is_empty() => {}
            _ => {
                return Err(invalid(
                    "a rule answers with a reply, or closes, reviews, sends back, \
                     asks to land or batches without one",
                ));
            }
        }
        for (field, value) in [
            ("checks", &self.checks),
            ("does", &self.does),
            ("escalate", &self.escalate),
        ] {
            if value.len() > MAX_TEXT || value.contains(['\n', '\r']) {
                return Err(invalid(format!("{field} must be one short line")));
            }
        }
        match (self.mode, &self.act_thread) {
            (ScreenMode::Act, Some(thread)) => check_thread_id(thread)?,
            (ScreenMode::Act, None) => {
                return Err(invalid(
                    "a rule in act needs the owner thread that names it",
                ));
            }
            (ScreenMode::Shadow, None) => {}
            (ScreenMode::Shadow, Some(_)) => {
                return Err(invalid("a rule in shadow has no act thread"));
            }
        }
        if let Some(reason) = &self.shadow_reason
            && (self.mode != ScreenMode::Shadow
                || reason.trim().is_empty()
                || reason.len() > MAX_REASON
                || reason.contains(['\n', '\r']))
        {
            return Err(invalid(
                "a shadow reason is one short line on a rule in shadow",
            ));
        }
        if parse_stamp(&self.expires).is_none() {
            return Err(invalid(
                "expires must be a UTC timestamp (YYYYMMDDTHHMMSSZ)",
            ));
        }
        if let Some(stamp) = &self.retired_at
            && parse_stamp(stamp).is_none()
        {
            return Err(invalid(
                "retired_at must be a UTC timestamp (YYYYMMDDTHHMMSSZ)",
            ));
        }
        Ok(())
    }

    pub fn is_active(&self, now: DateTime<Utc>) -> bool {
        self.retired_at.is_none() && parse_stamp(&self.expires).is_some_and(|t| t > now)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScreenLog {
    pub seq: u64,
    pub rule: Option<String>,
    pub action: ScreenAction,
    #[serde(default)]
    pub reply: String,
    pub mode: ScreenMode,
    pub model: String,
}

impl ScreenLog {
    /// Only these records can come from the deterministic delivery stage.
    pub fn validate_delivery(&self) -> Result<(), ProtoError> {
        self.validate()?;
        if self.mode != ScreenMode::Act
            || self.model != "none"
            || !matches!(self.action, ScreenAction::Defer | ScreenAction::Wake)
        {
            return Err(invalid("invalid controller delivery decision"));
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.seq == 0 || self.model.trim().is_empty() || self.model.contains(['\n', '\r']) {
            return Err(invalid(
                "a log entry needs a positive sequence and a model name",
            ));
        }
        if let Some(id) = &self.rule {
            check_rule_id(id)?;
        }
        match (self.action, &self.rule) {
            (ScreenAction::Defer, Some(_))
                if self.mode == ScreenMode::Act
                    && self.model == "none"
                    && self.reply.is_empty() =>
            {
                Ok(())
            }
            (
                ScreenAction::Close
                | ScreenAction::Review
                | ScreenAction::Sendback
                | ScreenAction::LandAsk
                | ScreenAction::Batch,
                Some(_),
            )
            | (ScreenAction::Wake, None)
                if self.reply.is_empty() =>
            {
                Ok(())
            }
            (ScreenAction::Answer, Some(_)) if !self.reply.trim().is_empty() => Ok(()),
            _ => Err(invalid("log action, rule and reply do not agree")),
        }
    }
}

pub fn check_rule_id(id: &str) -> Result<(), ProtoError> {
    if id.len() <= 32
        && id.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"-_".contains(&c))
    {
        Ok(())
    } else {
        Err(invalid("id must match ^[a-z][a-z0-9_-]{0,31}$"))
    }
}

/// An owner question: `q-` and eight lowercase hex digits.
pub fn check_thread_id(id: &str) -> Result<(), ProtoError> {
    if id.len() == 10
        && id.starts_with("q-")
        && id[2..]
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    {
        Ok(())
    } else {
        Err(invalid("a thread id looks like q-1234abcd"))
    }
}

fn unique_nonempty<T: Eq + std::hash::Hash>(values: &[T], field: &str) -> Result<(), ProtoError> {
    if values.is_empty() || values.iter().collect::<HashSet<_>>().len() != values.len() {
        return Err(invalid(format!(
            "{field} must be nonempty and contain no duplicates"
        )));
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> ProtoError {
    ProtoError::Screen(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule() -> ScreenRule {
        serde_json::from_str(
            r#"{
            "id":"progress", "kinds":["note"], "roles":["implementor"],
            "when":"The note reports routine progress.", "action":"close",
            "cites":"hgl-ai#185", "expires":"20300101T000000Z"
        }"#,
        )
        .unwrap()
    }

    #[test]
    fn rule_checks_and_expiry() {
        let base = rule();
        base.validate().unwrap();
        assert_eq!(base.mode, ScreenMode::Shadow);
        assert!(base.is_active(parse_stamp("20291231T235959Z").unwrap()));
        assert!(!base.is_active(parse_stamp("20300101T000000Z").unwrap()));
        for invalid in [
            ScreenRule {
                id: "rule.>".into(),
                ..rule()
            },
            ScreenRule {
                kinds: vec![],
                ..rule()
            },
            ScreenRule {
                roles: vec![Role::Reviewer; 2],
                ..rule()
            },
            ScreenRule {
                when: "Two\nlines".into(),
                ..rule()
            },
            ScreenRule {
                cites: " ".into(),
                ..rule()
            },
            ScreenRule {
                action: ScreenAction::Wake,
                ..rule()
            },
            ScreenRule {
                action: ScreenAction::Answer,
                ..rule()
            },
            ScreenRule {
                reply: "reply on close".into(),
                ..rule()
            },
            ScreenRule {
                expires: "20300230T000000Z".into(),
                ..rule()
            },
        ] {
            assert!(invalid.validate().is_err(), "{invalid:?}");
        }
        let retired = ScreenRule {
            retired_at: Some("20291231T235959Z".into()),
            ..base
        };
        retired.validate().unwrap();
        assert!(!retired.is_active(parse_stamp("20291231T235959Z").unwrap()));
    }

    #[test]
    fn the_new_actions_hold_no_reply_and_wake_is_not_a_rule() {
        for action in [
            ScreenAction::Review,
            ScreenAction::Sendback,
            ScreenAction::LandAsk,
            ScreenAction::Batch,
        ] {
            ScreenRule { action, ..rule() }.validate().unwrap();
            let with_reply = ScreenRule {
                action,
                reply: "text".into(),
                ..rule()
            };
            assert!(with_reply.validate().is_err(), "{action:?}");
        }
        assert!(
            ScreenRule {
                action: ScreenAction::Defer,
                ..rule()
            }
            .validate()
            .is_err()
        );
        let wire: ScreenAction = serde_json::from_str("\"land-ask\"").unwrap();
        assert_eq!(wire, ScreenAction::LandAsk);
        assert_eq!(serde_json::to_string(&wire).unwrap(), "\"land-ask\"");
        // Old log rows say `forward` for what is now `wake`.
        assert_eq!(
            serde_json::from_str::<ScreenAction>("\"forward\"").unwrap(),
            ScreenAction::Wake
        );
    }

    #[test]
    fn a_rule_is_in_act_only_with_an_owner_thread() {
        let acting = ScreenRule {
            mode: ScreenMode::Act,
            ..rule()
        };
        assert!(acting.validate().is_err(), "act without a thread");
        ScreenRule {
            act_thread: Some("q-1234abcd".into()),
            ..acting.clone()
        }
        .validate()
        .unwrap();
        for thread in [
            "",
            "c-1234abcd",
            "q-1234ABCD",
            "q-1234abc",
            "q-1234abcg",
            "thread",
        ] {
            let bad = ScreenRule {
                act_thread: Some(thread.into()),
                ..acting.clone()
            };
            assert!(bad.validate().is_err(), "{thread:?}");
        }
        let shadow_with_thread = ScreenRule {
            act_thread: Some("q-1234abcd".into()),
            ..rule()
        };
        assert!(shadow_with_thread.validate().is_err());
        // The JSON a person writes cannot name the mode without the thread.
        let json = r#"{"id":"x","kinds":["note"],"roles":["implementor"],"when":"w",
            "action":"close","cites":"hgl-ai#1","mode":"act","expires":"20300101T000000Z"}"#;
        let parsed: ScreenRule = serde_json::from_str(json).unwrap();
        assert!(parsed.validate().is_err());
        for reason in ["", "two\nlines"] {
            let bad = ScreenRule {
                shadow_reason: Some(reason.into()),
                ..rule()
            };
            assert!(bad.validate().is_err(), "{reason:?}");
        }
        ScreenRule {
            shadow_reason: Some("two misroutes".into()),
            ..rule()
        }
        .validate()
        .unwrap();
    }

    #[test]
    fn the_draft_rules_load_in_shadow() {
        let rules: Vec<ScreenRule> =
            serde_json::from_str(include_str!("../tests/fixtures/screen_rules_draft1.json"))
                .unwrap();
        let ids: Vec<&str> = rules.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["r1", "r2", "r3", "r4", "r5", "r6", "r7"]);
        for rule in &rules {
            rule.validate().unwrap();
            assert_eq!(rule.mode, ScreenMode::Shadow, "{}", rule.id);
            assert!(rule.act_thread.is_none());
        }
    }

    #[test]
    fn log_record_checks() {
        let rec = ScreenLog {
            seq: 3,
            rule: Some("known-block".into()),
            action: ScreenAction::Answer,
            reply: "A known issue.".into(),
            mode: ScreenMode::Shadow,
            model: "test-model".into(),
        };
        rec.validate().unwrap();
        let encoded = serde_json::to_string(&rec).unwrap();
        assert_eq!(serde_json::from_str::<ScreenLog>(&encoded).unwrap(), rec);
        for invalid in [
            ScreenLog {
                seq: 0,
                ..rec.clone()
            },
            ScreenLog {
                rule: None,
                ..rec.clone()
            },
            ScreenLog {
                reply: String::new(),
                ..rec.clone()
            },
            ScreenLog {
                model: " ".into(),
                ..rec.clone()
            },
            ScreenLog {
                action: ScreenAction::Wake,
                ..rec
            },
        ] {
            assert!(invalid.validate().is_err(), "{invalid:?}");
        }
    }
}
