//! Strict review rows from v2 review_policy and review_facts (#2900).
//! The document schema checks object vs array and rejects explicit nulls
//! before serde decodes the rows. The rules journal keeps the metadata.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// Longest rule, path, stage or reviewer-group id.
pub const MAX_ID: usize = 64;
/// Most rules, paths per rule, stages per path and globs per list.
pub const MAX_RULES: usize = 64;
pub const MAX_PATHS: usize = 8;
pub const MAX_STAGES: usize = 8;
pub const MAX_GLOBS: usize = 32;
/// Longest glob.
pub const MAX_GLOB: usize = 128;

/// How a receipt is authenticated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Proof {
    /// The hub authenticated the sender.
    Sender,
    /// Signed by the reviewer's pinned key.
    Key,
    /// Shared intake, signed by the bridge that the public registry binds to the seat,
    /// with an authenticated matching request.
    Bridge,
    /// The bridge's stamp and the live seat record agree; the sender is not authenticated.
    Stamp,
}

/// How a receipt reaches this head: `exact`, or the kind of the carry proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Carry {
    Exact,
    Merge,
    SamePatch,
    Generated,
    Delta,
}

/// How the receipt's reviewed main must relate to current main.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MainNeed {
    /// Whatever main it reviewed, carried or not.
    Any,
    /// Current main, or an earlier one whose changes since git proves disjoint.
    Disjoint,
    /// Current main only.
    Current,
}

/// Base comparison for a train member with a predecessor (#6020).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TrainMain {
    Stacked,
    Disjoint,
    Current,
    Any,
}

/// Who may review: each key a list of globs (`*`, `?`) over the receipt's recorded
/// text. A missing key accepts anything; an unknown value never matches a present key.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reviewer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<Vec<String>>,
}

impl Reviewer {
    /// The present keys in a fixed order, each with its globs.
    pub fn keys(&self) -> impl Iterator<Item = (&'static str, &[String])> {
        [
            ("seat", &self.seat),
            ("family", &self.family),
            ("model", &self.model),
            ("effort", &self.effort),
            ("runtime", &self.runtime),
        ]
        .into_iter()
        .filter_map(|(k, v)| v.as_deref().map(|v| (k, v)))
    }
}

/// A stage's reviewer: a named group from `[reviewers]` or an inline table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ReviewerRef {
    Named(String),
    Inline(Reviewer),
}

/// What a rule applies to. Every present key must hold; an absent one accepts anything.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct When {
    /// Globs over the repository name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<Vec<String>>,
    /// Every author family matches one of these.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authors_within: Option<Vec<String>>,
    /// Some author family matches one of these.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authors_include: Option<Vec<String>>,
    /// The task's `complexity:` label text; the value `unknown` also takes a class that
    /// is not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<Vec<String>>,
    /// The task's `risk:` label text; `unknown` as for `class`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk: Option<Vec<String>>,
}

impl When {
    pub fn keys(&self) -> impl Iterator<Item = (&'static str, &[String])> {
        [
            ("repo", &self.repo),
            ("authors_within", &self.authors_within),
            ("authors_include", &self.authors_include),
            ("class", &self.class),
            ("risk", &self.risk),
        ]
        .into_iter()
        .filter_map(|(k, v)| v.as_deref().map(|v| (k, v)))
    }
}

/// A set of facts a stage may exclude a receipt's family or seat from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Exclusion {
    Authors,
    Signers,
    Contributors,
    /// The receipt that took an earlier stage of the same path.
    Stage(String),
}

impl Exclusion {
    fn parse(s: &str) -> Result<Self, String> {
        Ok(match s {
            "authors" => Self::Authors,
            "signers" => Self::Signers,
            "contributors" => Self::Contributors,
            _ => match s.strip_prefix("stage:") {
                Some(id) => Self::Stage(id.to_string()),
                None => {
                    return Err(format!(
                        "`{s}` is not authors, signers, contributors or stage:<id>"
                    ));
                }
            },
        })
    }
}

impl std::fmt::Display for Exclusion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Authors => f.write_str("authors"),
            Self::Signers => f.write_str("signers"),
            Self::Contributors => f.write_str("contributors"),
            Self::Stage(id) => write!(f, "stage:{id}"),
        }
    }
}

impl Serialize for Exclusion {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Exclusion {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// One review a path needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stage {
    pub id: String,
    /// Absent: any reviewer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer: Option<ReviewerRef>,
    /// The proofs that count.
    pub proof: Vec<Proof>,
    pub main: MainNeed,
    /// Singles, first members and stages without this field use main.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub train_main: Option<TrainMain>,
    /// The carry kinds that count besides `exact`.
    #[serde(default)]
    pub carry: Vec<Carry>,
    /// Earlier stages whose receipts this one must be later than.
    #[serde(default)]
    pub after: Vec<String>,
    /// Families the receipt's may not be in: `contributors` names the authors' families.
    #[serde(default)]
    pub family_not_in: Vec<Exclusion>,
    /// Seats the receipt's may not be: `contributors` or an earlier stage's.
    #[serde(default)]
    pub seat_not_in: Vec<Exclusion>,
    /// The receipt must be later than every finding at the head.
    #[serde(default)]
    pub after_findings: bool,
    /// Whether a receipt counts whose family wrote the change (#3470). Absent: no.
    #[serde(default)]
    pub writer_family_counts: bool,
}

/// Alternative ways to satisfy a rule, in order of preference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Path {
    pub id: String,
    #[serde(default)]
    pub stage: Vec<Stage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub id: String,
    #[serde(default)]
    pub when: When,
    #[serde(default)]
    pub path: Vec<Path>,
}

/// The parsed policy text. The first rule whose `when` matches is the rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    #[serde(default)]
    pub reviewers: BTreeMap<String, Reviewer>,
    #[serde(default)]
    pub rule: Vec<Rule>,
}

fn check_id(what: &str, id: &str) -> Result<(), String> {
    let ok = !id.is_empty()
        && id.len() <= MAX_ID
        && id.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.');
    if ok {
        Ok(())
    } else {
        Err(format!(
            "{what} id `{}` is not 1 to {MAX_ID} of [A-Za-z0-9._-], starting alphanumeric",
            crate::redact::single_line(id, 80)
        ))
    }
}

fn check_globs(at: &str, key: &str, globs: &[String]) -> Result<(), String> {
    if globs.is_empty() || globs.len() > MAX_GLOBS {
        return Err(format!("{at}: {key} lists 1 to {MAX_GLOBS} values"));
    }
    for g in globs {
        if g.is_empty() || g.len() > MAX_GLOB || g.chars().any(char::is_control) {
            return Err(format!(
                "{at}: {key} values are 1 to {MAX_GLOB} bytes of one line"
            ));
        }
    }
    Ok(())
}

impl Policy {
    pub fn validate(&self) -> Result<(), String> {
        for (name, r) in &self.reviewers {
            check_id("reviewer group", name)?;
            for (k, globs) in r.keys() {
                check_globs(&format!("reviewers.{name}"), k, globs)?;
            }
        }
        if self.rule.is_empty() || self.rule.len() > MAX_RULES {
            return Err(format!("the policy has 1 to {MAX_RULES} rules"));
        }
        let mut rules = BTreeSet::new();
        for rule in &self.rule {
            check_id("rule", &rule.id)?;
            if !rules.insert(rule.id.as_str()) {
                return Err(format!("rule {} appears twice", rule.id));
            }
            for (k, globs) in rule.when.keys() {
                check_globs(&format!("rule {}: when", rule.id), k, globs)?;
            }
            if rule.path.is_empty() || rule.path.len() > MAX_PATHS {
                return Err(format!("rule {} has 1 to {MAX_PATHS} paths", rule.id));
            }
            let mut paths = BTreeSet::new();
            for path in &rule.path {
                let at = format!("rule {}, path {}", rule.id, path.id);
                check_id("path", &path.id)?;
                if !paths.insert(path.id.as_str()) {
                    return Err(format!("{at} appears twice"));
                }
                if path.stage.is_empty() || path.stage.len() > MAX_STAGES {
                    return Err(format!("{at} has 1 to {MAX_STAGES} stages"));
                }
                self.check_stages(&at, &path.stage)?;
            }
        }
        Ok(())
    }

    fn check_stages(&self, at: &str, stages: &[Stage]) -> Result<(), String> {
        let mut earlier: BTreeSet<&str> = BTreeSet::new();
        for s in stages {
            check_id("stage", &s.id)?;
            let at = format!("{at}, stage {}", s.id);
            if earlier.contains(s.id.as_str()) {
                return Err(format!("{at} appears twice"));
            }
            match &s.reviewer {
                None => {}
                Some(ReviewerRef::Named(n)) if self.reviewers.contains_key(n) => {}
                Some(ReviewerRef::Named(n)) => {
                    return Err(format!(
                        "{at}: no reviewer group `{}`",
                        crate::redact::single_line(n, 80)
                    ));
                }
                Some(ReviewerRef::Inline(r)) => {
                    for (k, globs) in r.keys() {
                        check_globs(&format!("{at}: reviewer"), k, globs)?;
                    }
                }
            }
            if s.proof.is_empty() {
                return Err(format!(
                    "{at}: proof lists at least one of sender, key, bridge, stamp"
                ));
            }
            // Authors and signers are families: no seat is recorded for them.
            if let Some(e) = s
                .seat_not_in
                .iter()
                .find(|e| matches!(e, Exclusion::Authors | Exclusion::Signers))
            {
                return Err(format!(
                    "{at}: seat_not_in names contributors or stage:<id>, not {e}"
                ));
            }
            let refs = s.after.iter().map(String::as_str).chain(
                s.family_not_in
                    .iter()
                    .chain(&s.seat_not_in)
                    .filter_map(|e| match e {
                        Exclusion::Stage(id) => Some(id.as_str()),
                        _ => None,
                    }),
            );
            for r in refs {
                if !earlier.contains(r) {
                    return Err(format!(
                        "{at}: `{}` is not an earlier stage of its path",
                        crate::redact::single_line(r, 80)
                    ));
                }
            }
            earlier.insert(&s.id);
        }
        Ok(())
    }

    #[cfg(test)]
    /// The reviewer a stage names, resolved.
    pub fn reviewer<'a>(&'a self, stage: &'a Stage) -> Option<&'a Reviewer> {
        match stage.reviewer.as_ref()? {
            ReviewerRef::Named(n) => self.reviewers.get(n),
            ReviewerRef::Inline(r) => Some(r),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(text: &str, example: &str) -> Policy {
        let rows: serde_json::Value = toml::from_str(text).unwrap();
        let doc: serde_json::Value = serde_json::from_str(example).unwrap();
        assert_eq!(doc["review"], rows);
        crate::validate::typed(&doc).unwrap();
        serde_json::from_value(rows).unwrap()
    }
    #[test]
    fn both_dated_documents_parse() {
        let p = fixture(
            include_str!("../tests/fixtures/2026-12-19.toml"),
            include_str!(
                "../../../contracts/rules/doc.rules.v2.examples/ok/review-2026-12-19.json"
            ),
        );
        assert_eq!(
            p.rule.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["gpt-only", "other-family"]
        );
        let stages = &p.rule[0].path[0].stage;
        assert_eq!(stages[1].after, ["first"]);
        assert_eq!(
            stages[1].seat_not_in,
            [Exclusion::Contributors, Exclusion::Stage("first".into())]
        );
        assert_eq!(
            p.reviewer(&stages[1]).unwrap().model.as_deref().unwrap(),
            ["gemini-*-carbon*"]
        );
        let other = &p.rule[1].path[0].stage[0];
        assert!(other.reviewer.is_none());
        assert_eq!(other.main, MainNeed::Any);
        assert_eq!(other.train_main, None);
        assert!(
            serde_json::to_value(other)
                .unwrap()
                .get("train_main")
                .is_none()
        );
        assert_eq!(other.carry.len(), 4);
        let p = fixture(
            include_str!("../tests/fixtures/2026-12-14.toml"),
            include_str!(
                "../../../contracts/rules/doc.rules.v2.examples/ok/review-2026-12-14.json"
            ),
        );
        assert_eq!(
            p.rule[0].when.class.as_deref().unwrap(),
            ["complex", "unknown"]
        );
        assert_eq!(p.rule[0].path.len(), 2);
        assert!(p.rule[0].path[1].stage[1].family_not_in.is_empty());
    }

    #[test]
    fn the_closed_sets_spell_as_the_policy_does() {
        for (p, s) in [
            (Proof::Sender, "sender"),
            (Proof::Key, "key"),
            (Proof::Bridge, "bridge"),
            (Proof::Stamp, "stamp"),
        ] {
            assert_eq!(serde_json::from_value::<Proof>(s.into()).unwrap(), p);
            assert_eq!(serde_json::to_value(p).unwrap(), s);
        }
        for (c, s) in [
            (Carry::Exact, "exact"),
            (Carry::Merge, "merge"),
            (Carry::SamePatch, "same-patch"),
            (Carry::Generated, "generated"),
            (Carry::Delta, "delta"),
        ] {
            assert_eq!(serde_json::from_value::<Carry>(s.into()).unwrap(), c);
            assert_eq!(serde_json::to_value(c).unwrap(), s);
        }
        for (choice, name) in [
            (TrainMain::Stacked, "stacked"),
            (TrainMain::Disjoint, "disjoint"),
            (TrainMain::Current, "current"),
            (TrainMain::Any, "any"),
        ] {
            assert_eq!(
                serde_json::from_value::<TrainMain>(name.into()).unwrap(),
                choice
            );
            assert_eq!(serde_json::to_value(choice).unwrap(), name);
        }
        assert!(serde_json::from_str::<MainNeed>("\"stacked\"").is_err());
        assert!(serde_json::from_str::<TrainMain>("\"unknown\"").is_err());
        assert!(serde_json::from_str::<Proof>("\"trust\"").is_err());
        assert!(serde_json::from_str::<Carry>("\"rebase\"").is_err());
    }
}
