//! The hub's pre-check rule list and its validation.
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleList {
    pub rules: Vec<Rule>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub id: String,
    pub status: Status,
    pub kind: Kind,
    pub catches: String,
    pub check: String,
    pub applies: Vec<String>,
    pub ask: String,
    pub example: String,
    pub sources: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repos: Option<Vec<String>>,
    /// Architect-confirmed replacement lint, test or gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enforced_by: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Trial,
    Active,
    Retired,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Mechanical,
    Judgement,
}

impl Rule {
    /// An omitted scope covers every repo. Names can be short or owner-qualified.
    pub fn applies_to_repo(&self, repo: &str, full_repo: &str) -> bool {
        self.repos.as_ref().is_none_or(|repos| {
            repos
                .iter()
                .any(|name| name.eq_ignore_ascii_case(repo) || name.eq_ignore_ascii_case(full_repo))
        })
    }
}

impl RuleList {
    pub fn validate(&self) -> Result<(), String> {
        if self.rules.len() > 30 {
            return Err("at most 30 rules are allowed".into());
        }
        let mut ids = HashSet::new();
        for r in &self.rules {
            if !valid_rule_id(&r.id) || !ids.insert(&r.id) {
                return Err("invalid or duplicate rule id".into());
            }
            if [&r.catches, &r.check, &r.ask, &r.example]
                .iter()
                .any(|s| s.trim().is_empty())
                || [&r.applies, &r.sources]
                    .iter()
                    .any(|v| v.is_empty() || v.iter().any(|s| s.trim().is_empty()))
                || r.repos
                    .as_ref()
                    .is_some_and(|v| v.is_empty() || v.iter().any(|s| s.trim().is_empty()))
                || r.enforced_by.as_ref().is_some_and(|v| v.trim().is_empty())
            {
                return Err(format!("rule {} has empty fields", r.id));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredRules {
    pub reason: String,
    pub rules: Vec<Rule>,
}

pub fn valid_rule_id(id: &str) -> bool {
    id.strip_prefix("PC-").is_some_and(|n| {
        !n.starts_with('0')
            && n.bytes().all(|c| c.is_ascii_digit())
            && n.parse::<u32>().is_ok_and(|v| v > 0)
    })
}

/// Counters for one rule, stored independently of the list.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleCounters {
    pub fires: u64,
    pub catches: u64,
    pub false_positives: u64,
    pub misses: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    fn rule() -> Rule {
        serde_json::from_str(r#"{"id":"PC-1","status":"trial","kind":"judgement","catches":"x","check":"x","applies":["*"],"ask":"x","example":"x","sources":["example"]}"#).unwrap()
    }
    #[test]
    fn validates_rule_count_ids_and_fields() {
        let mut list = RuleList {
            rules: vec![rule()],
        };
        assert!(list.validate().is_ok());
        list.rules.push(rule());
        assert!(list.validate().is_err());
        list.rules = (1..=31)
            .map(|i| {
                let mut r = rule();
                r.id = format!("PC-{i}");
                r
            })
            .collect();
        assert!(list.validate().is_err());
        list.rules = vec![rule()];
        list.rules[0].id = "PC-4294967296".into();
        assert!(list.validate().is_err());
        list.rules[0].id = "PC-1".into();
        list.rules[0].check = " ".into();
        assert!(list.validate().is_err());
        assert!(serde_json::from_str::<Rule>(r#"{"id":"PC-1","status":"invented"}"#).is_err());
    }
}

/// Only the worker and coordinator have access to the expiring run mailbox.
pub const RUN_REQUEST_KEYS: &str = "precheck.request.*.*";
pub const RUN_CLAIM_KEYS: &str = "precheck.claim.*.*";
pub const RUN_REPLY_KEYS: &str = "precheck.reply.*.*";
pub const MAX_PROMPT_BYTES: usize = 128 * 1024;
pub const MAX_REPLY_BYTES: usize = 64 * 1024;
pub const MODEL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
pub const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(150);
pub const RUN_RETENTION: std::time::Duration = std::time::Duration::from_secs(30 * 60);

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunId {
    pub digest: String,
    pub binding: crate::Seat,
}

impl RunId {
    pub fn valid(&self) -> bool {
        crate::check_head(&self.digest).is_ok() && !self.binding.is_reserved()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelBinding {
    pub runtime: crate::Runtime,
    pub family: crate::Family,
    pub model: String,
    pub effort: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunRequest {
    pub id: RunId,
    pub model: ModelBinding,
    pub prompt: String,
}

impl RunRequest {
    pub fn valid(&self) -> bool {
        self.id.valid()
            && !self.prompt.is_empty()
            && self.prompt.len() <= MAX_PROMPT_BYTES
            && self.model.model.len() <= 120
            && self
                .model
                .effort
                .as_ref()
                .is_none_or(|effort| effort.len() <= 32)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tokens {
    pub input: u64,
    pub output: u64,
    pub cached_input: u64,
    pub reasoning: u64,
    pub cache_write: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelStatus {
    Complete,
    Failed,
    TimedOut,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunReply {
    pub status: ModelStatus,
    pub text: String,
    pub tokens: Option<Tokens>,
}

impl RunReply {
    pub fn unavailable(status: ModelStatus) -> Self {
        Self {
            status,
            text: String::new(),
            tokens: None,
        }
    }

    pub fn valid(&self) -> bool {
        self.text.len() <= MAX_REPLY_BYTES
            && (self.status == ModelStatus::Complete || self.text.is_empty())
    }
}
