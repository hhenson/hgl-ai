//! tier::for_routing and the landing requirements at the assessed tier.
use crate::{Requirement, Risk};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, num::NonZeroU64};

#[derive(Debug, Deserialize)]
pub struct LandingSettings {
    github: Github,
    #[serde(rename = "landing")]
    _landing: Landing,
}

#[derive(Debug, Deserialize)]
struct Landing {
    #[serde(rename = "overriders")]
    _overriders: Vec<String>,
    // The lander acts on these; the coordinator only refuses a malformed row.
    #[serde(default, rename = "revoked")]
    _revoked: Vec<Revoked>,
}

#[derive(Debug, Deserialize)]
struct Revoked {
    #[serde(rename = "identity")]
    _identity: BridgeIdentity,
    #[serde(default, rename = "through_seq")]
    _through_seq: Option<NonZeroU64>,
}

// bridge.<host>: one fleet host token of 1 to 32 characters of a-z, 0-9 and
// hyphen, not starting with a hyphen.
#[derive(Debug, Deserialize)]
#[serde(try_from = "String")]
struct BridgeIdentity;
impl TryFrom<String> for BridgeIdentity {
    type Error = &'static str;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        let host = value.strip_prefix("bridge.").unwrap_or_default();
        let mut chars = host.chars();
        let first = chars
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
        let rest = chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        (first && rest && host.len() <= 32)
            .then_some(Self)
            .ok_or("invalid revoked identity")
    }
}

#[derive(Debug, Deserialize)]
struct Github {
    gate: BTreeMap<String, Gate>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Gate {
    #[serde(deserialize_with = "tier3_paths")]
    tier3_paths: Option<Vec<String>>,
    review_receipt: Option<bool>,
    tiers: BTreeMap<String, Tier>,
    owner_bar: bool,
    bar: Bar,
    signoff_paths: Vec<String>,
    #[serde(rename = "gpt_review_waiver")]
    _waiver: Option<Disabled>,
    #[serde(rename = "train_wait_minutes")]
    _wait: Option<NonZeroU64>,
    #[serde(rename = "hosted")]
    _hosted: Option<Hosted>,
    #[serde(rename = "units")]
    _units: BTreeMap<String, Unit>,
}

// Only an omitted field leaves the defaults unresolved. An explicit
// array replaces them, including when it has no entries.
fn tier3_paths<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<Vec<String>>, D::Error> {
    let paths = Vec::<String>::deserialize(input)?;
    if paths.iter().any(String::is_empty) {
        return Err(serde::de::Error::custom("empty tier3_paths prefix"));
    }
    Ok(Some(paths))
}

#[derive(Debug, Deserialize)]
#[serde(try_from = "bool")]
struct Disabled;
impl TryFrom<bool> for Disabled {
    type Error = &'static str;
    fn try_from(value: bool) -> Result<Self, Self::Error> {
        (!value).then_some(Self).ok_or("unsupported review waiver")
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Hosted {
    Required,
    Advisory,
}

#[derive(Debug, Deserialize)]
struct Unit {
    #[serde(rename = "verdicts")]
    _verdicts: Vec<Platform>,
    #[serde(default, rename = "left_out")]
    _left_out: Vec<Platform>,
}

#[derive(Debug, Deserialize)]
#[serde(try_from = "String")]
struct Platform;
impl TryFrom<String> for Platform {
    type Error = &'static str;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.split_once('-') {
            Some(("linux" | "macos" | "windows", "arm64" | "x86_64")) => Ok(Self),
            _ => Err("invalid unit platform"),
        }
    }
}

#[derive(Debug, Deserialize)]
struct Tier {
    review_receipt: Option<bool>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Bar {
    #[default]
    Architect,
    Owner,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Assessment {
    pub tier: u8,
    pub review_receipt: bool,
    pub bar: Option<Bar>,
}

const TIER_LABELS: [(u8, &str); 3] = [(3, "tier-3"), (2, "tier-2"), (1, "tier-1")];

pub(crate) fn has_label(labels: &[String], name: &str) -> bool {
    labels.iter().any(|label| label.eq_ignore_ascii_case(name))
}

// PR history needs only the floors, even for a large label snapshot.
pub(crate) fn pr_floors(labels: &[String]) -> Vec<String> {
    TIER_LABELS
        .into_iter()
        .map(|(_, name)| name)
        .chain(["risk-high"])
        .filter(|name| has_label(labels, name))
        .map(str::to_owned)
        .collect()
}

fn highest_tier(labels: &[String]) -> Option<u8> {
    TIER_LABELS
        .into_iter()
        .find_map(|(tier, name)| has_label(labels, name).then_some(tier))
}

fn touches(files: &[String], prefixes: &[String]) -> bool {
    files
        .iter()
        .any(|path| prefixes.iter().any(|prefix| path.starts_with(prefix)))
}

// The v1 comparison has paths but no line counts. No small-fix discount.
// Path lists belong to the landing file, never to a particular repository here.
fn classify_diff(prefixes: &[String], files: &[String], risk_high: bool) -> u8 {
    if risk_high || touches(files, prefixes) {
        3
    } else {
        2
    }
}

impl LandingSettings {
    pub(crate) fn for_routing(
        &self,
        repo: &str,
        files: &[String],
        issue: &[String],
        pr: &[String],
        class: Requirement,
    ) -> Result<Assessment, &'static str> {
        let gate = self
            .github
            .gate
            .get(repo)
            .ok_or("missing landing settings")?;
        let risk_high = [issue, pr]
            .iter()
            .any(|labels| has_label(labels, "risk-high"));
        let prefixes = gate
            .tier3_paths
            .as_deref()
            .ok_or("unresolved tier3_paths defaults")?;
        let mut tier = classify_diff(prefixes, files, risk_high)
            .max(highest_tier(pr).unwrap_or(0))
            .max(highest_tier(issue).unwrap_or(0));
        if class.risk == Risk::Sensitive {
            tier = tier.max(3);
        }
        let bar = (gate.owner_bar
            && (gate.bar == Bar::Owner
                || gate.signoff_paths.is_empty()
                || touches(files, &gate.signoff_paths)))
        .then_some(gate.bar);
        let review_receipt = bar == Some(Bar::Architect)
            || gate
                .tiers
                .get(&tier.to_string())
                .and_then(|t| t.review_receipt)
                .or(gate.review_receipt)
                .unwrap_or(true);
        Ok(Assessment {
            tier,
            review_receipt,
            bar,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Complexity;

    #[test]
    fn tier_three_prefixes_require_an_array_of_nonempty_strings() {
        use serde_json::json;
        let file = r#"
            [github.gate.demo]
            tier3_paths = [""]
            [landing]
            overriders = []
        "#;
        assert!(toml::from_str::<LandingSettings>(file).is_err());
        for paths in [json!(null), json!("path"), json!([1]), json!(["ok/", ""])] {
            let file = json!({
                "github":{"gate":{"demo":{"tier3_paths":paths}}},
                "landing":{"overriders":[]}
            });
            assert!(
                serde_json::from_value::<LandingSettings>(file).is_err(),
                "{paths}"
            );
        }
    }

    #[test]
    fn tier_paths_and_precedence() {
        let settings: LandingSettings = toml::from_str(
            r#"
            [github.gate.demo]
            tier3_paths = ["sensitive/"]
            review_receipt = false
            owner_bar = true
            signoff_paths = ["design/"]
            [github.gate.demo.tiers.3]
            review_receipt = true
            [landing]
            overriders = []
        "#,
        )
        .unwrap();
        let ordinary = Requirement {
            complexity: Complexity::Standard,
            risk: Risk::Ordinary,
        };
        for (path, issue, pr, tier, receipt, bar) in [
            ("src/lib.rs", "", "tier-2", 2, false, None),
            ("sensitive/gate.rs", "", "tier-1", 3, true, None),
            ("src/lib.rs", "", "tier-3", 3, true, None),
            ("src/lib.rs", "risk-high", "", 3, true, None),
            ("design/card", "", "", 2, true, Some(Bar::Architect)),
        ] {
            let assessment = settings
                .for_routing(
                    "demo",
                    &[path.into()],
                    &[issue.into()],
                    &[pr.into()],
                    ordinary,
                )
                .unwrap();
            assert_eq!(
                assessment,
                Assessment {
                    tier,
                    review_receipt: receipt,
                    bar
                },
                "{path}"
            );
        }
        assert!(
            settings
                .for_routing("absent", &[], &[], &[], ordinary)
                .is_err()
        );
    }

    #[test]
    fn owner_approval_does_not_request_architect_signoff() {
        let settings:LandingSettings=serde_json::from_value(serde_json::json!({
            "github":{"gate":{"demo":{"owner_bar":true,"bar":"owner","tier3_paths":[],"signoff_paths":["elsewhere/"]}}},
            "landing":{"overriders":[]}
        })).unwrap();
        let assessment = settings
            .for_routing(
                "demo",
                &["src/lib.rs".into()],
                &[],
                &[],
                Requirement {
                    complexity: Complexity::Simple,
                    risk: Risk::Low,
                },
            )
            .unwrap();
        assert_eq!(assessment.bar, Some(Bar::Owner));
        assert!(assessment.review_receipt);
    }
}
