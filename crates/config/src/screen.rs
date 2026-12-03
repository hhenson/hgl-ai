//! Deterministic delivery rules for a headless controller.
use hgl_ai_proto::{Kind, Role, Seat, screen::check_rule_id};
use serde::{Deserialize, Serialize};

use crate::{ConfigError, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
    CoordinatorDigest,
    ScreenDigest,
    BridgeNotice,
    Routed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeferRule {
    pub id: String,
    pub kind: Kind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<Role>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Controller {
    /// Explicit wake kinds take precedence over defer rules.
    pub wake: Vec<Kind>,
    pub operators: Vec<Seat>,
    pub defer: Vec<DeferRule>,
    /// Dedicated `controller-bridge` hub credential for durable release decisions (hgl-ai#764).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_file: Option<String>,
}

impl Default for Controller {
    fn default() -> Self {
        use Source::*;
        let rule = |id: &str, kind, role, source| DeferRule {
            id: id.into(),
            kind,
            role,
            source,
        };
        Self {
            wake: vec![Kind::Question, Kind::Answer, Kind::Blocked, Kind::Tick],
            operators: vec![Seat::new("operator").expect("valid seat")],
            defer: vec![
                rule("routed-ready", Kind::Ready, None, Some(Routed)),
                rule("routed-receipt", Kind::Receipt, None, Some(Routed)),
                rule("routing-digest", Kind::Note, None, Some(CoordinatorDigest)),
                rule("shadow-digest", Kind::Note, None, Some(ScreenDigest)),
                rule("bridge-notice", Kind::Note, None, Some(BridgeNotice)),
                rule("triage-done", Kind::Done, Some(Role::Triage), None),
            ],
            credential_file: None,
        }
    }
}

impl Controller {
    pub(crate) fn is_default(&self) -> bool {
        self == &Self::default()
    }

    pub(crate) fn validate(&self) -> Result<()> {
        let mut ids = std::collections::HashSet::new();
        for rule in &self.defer {
            check_rule_id(&rule.id).map_err(|e| ConfigError::Invalid(e.to_string()))?;
            let supported = match rule.kind {
                Kind::Ready | Kind::Receipt => rule.source == Some(Source::Routed),
                Kind::Note => {
                    matches!(
                        rule.source,
                        Some(
                            Source::CoordinatorDigest | Source::ScreenDigest | Source::BridgeNotice
                        )
                    ) || rule.source.is_none() && rule.role.is_some()
                }
                Kind::Done => rule.source.is_none(),
                _ => false,
            };
            if !supported || !ids.insert(&rule.id) {
                return Err(ConfigError::Invalid(format!(
                    "invalid or duplicate controller defer rule {}",
                    rule.id
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn delivery_configuration_replaces_defaults_and_rejects_an_unconditional_ready() {
        let cfg: Controller = toml::from_str(
            r#"
            wake = ["done"]
            operators = ["dispatch"]
            defer = [{id="reviewed", kind="ready", source="routed", role="implementor"}]
        "#,
        )
        .unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.defer.len(), 1);
        assert_eq!(
            toml::from_str::<Controller>(&toml::to_string(&cfg).unwrap()).unwrap(),
            cfg
        );
        let mut bad = cfg;
        bad.defer[0].source = None;
        assert!(bad.validate().is_err());
    }
}
