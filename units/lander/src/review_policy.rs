//! Review rows judged at a retained rules revision. Only tests load TOML fixtures.

use std::collections::{BTreeMap, BTreeSet};

use hgl_ai_kit::{Doc, Hub, Revision, Time, clock::parse_stamp, hub};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use crate::review_facts::{Carry, Proof, Worst};
use crate::review_facts::{Fact, Receipt};
use crate::review_judge::Limits;

/// Longest document text.
pub const MAX_TEXT: usize = 32 << 10;
/// Longest rule, path, stage or reviewer-group id.
pub const MAX_ID: usize = 64;
/// Most rules, paths per rule, stages per path and globs per list.
pub const MAX_RULES: usize = 64;
pub const MAX_PATHS: usize = 8;
pub const MAX_STAGES: usize = 8;
pub const MAX_GLOBS: usize = 32;
/// Longest glob.
pub const MAX_GLOB: usize = 128;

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

impl MainNeed {
    pub fn as_str(self) -> &'static str {
        TrainMain::from(self).as_str()
    }
}

/// Only the optional train selector admits an exact receipt on published main.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TrainMain {
    Any,
    Stacked,
    Disjoint,
    Current,
}

impl From<MainNeed> for TrainMain {
    fn from(need: MainNeed) -> Self {
        match need {
            MainNeed::Any => Self::Any,
            MainNeed::Disjoint => Self::Disjoint,
            MainNeed::Current => Self::Current,
        }
    }
}

impl TrainMain {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Any => "any",
            Self::Stacked => "stacked",
            Self::Disjoint => "disjoint",
            Self::Current => "current",
        }
    }
}

/// A fact of a receipt that a stage can select on, in the order in which they are matched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Key {
    Seat,
    Family,
    Model,
    Effort,
    Runtime,
}

impl Key {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Seat => "seat",
            Self::Family => "family",
            Self::Model => "model",
            Self::Effort => "effort",
            Self::Runtime => "runtime",
        }
    }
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
    pub fn keys(&self) -> impl Iterator<Item = (Key, &[String])> {
        // Each field by name: a new one does not compile until it has its key.
        let Self {
            seat,
            family,
            model,
            effort,
            runtime,
        } = self;
        [
            (Key::Seat, seat),
            (Key::Family, family),
            (Key::Model, model),
            (Key::Effort, effort),
            (Key::Runtime, runtime),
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<Vec<String>>,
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
            ("labels", &self.labels),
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
    /// Used only above a preceding member of the same train (#6020).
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
    /// Whether a receipt of a family that wrote the change counts (#3470).
    #[serde(default)]
    pub writer_family_counts: bool,
}

impl Stage {
    /// The role of the worker that reviews at this place of a path.
    pub(crate) fn role(&self, index: usize) -> String {
        if index == 0 {
            "review".into()
        } else {
            format!("review-{}", self.id)
        }
    }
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
    #[serde(skip)]
    above_predecessor: bool,
    #[serde(default)]
    pub reviewers: BTreeMap<String, Reviewer>,
    #[serde(default)]
    pub rule: Vec<Rule>,
    /// The worst findings after which the next head is reviewed again (hgl-ai#9084).
    #[serde(default = "serious")]
    pub repeat_after: Vec<Worst>,
}

fn serious() -> Vec<Worst> {
    vec![Worst::P1]
}

pub(crate) fn is_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID
        && id.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
}

fn check_id(what: &str, id: &str, limits: &Limits) -> Result<(), String> {
    if is_id(id) {
        Ok(())
    } else {
        Err(format!(
            "{what} id `{}` is not 1 to {MAX_ID} of [A-Za-z0-9._-], starting alphanumeric",
            limits.policy_id(id)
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
    pub(crate) fn main_for(&self, stage: &Stage) -> TrainMain {
        if self.above_predecessor
            && let Some(need) = stage.train_main
        {
            return need;
        }
        stage.main.into()
    }

    /// Parse `text` and validate it: refuses TOML that does not parse, an unknown key, a
    /// reference to an unknown reviewer group or a stage that is not earlier in its path,
    /// a rule with no path and a path with no stage. So no document says "no review".
    #[cfg(test)]
    pub fn parse(text: &str) -> Result<Self, String> {
        if text.trim().is_empty() || text.len() > MAX_TEXT {
            return Err(format!("review policy: text must be 1 to {MAX_TEXT} bytes"));
        }
        if text
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t' && c != '\r')
        {
            return Err("review policy: text has control characters".into());
        }
        let limits = Limits::default();
        let bad = |e: String| format!("review policy: {}", limits.policy_error(&e));
        let table: toml::Table = toml::from_str(text).map_err(|e| bad(e.to_string()))?;
        Self::decode(
            &serde_json::to_value(table).map_err(|e| bad(e.to_string()))?,
            &limits,
        )
    }

    fn decode(raw: &Value, limits: &Limits) -> Result<Self, String> {
        check_shape(raw, limits).map_err(|e| format!("review policy: {e}"))?;
        let p = Self::deserialize(raw)
            .map_err(|e| format!("review policy: {}", limits.policy_error(&e.to_string())))?;
        p.validate(limits)
            .map_err(|e| format!("review policy: {e}"))?;
        Ok(p)
    }

    pub fn validate(&self, limits: &Limits) -> Result<(), String> {
        for (name, r) in &self.reviewers {
            check_id("reviewer group", name, limits)?;
            for (k, globs) in r.keys() {
                check_globs(&format!("reviewers.{name}"), k.as_str(), globs)?;
            }
        }
        if self.rule.is_empty() || self.rule.len() > MAX_RULES {
            return Err(format!("the policy has 1 to {MAX_RULES} rules"));
        }
        let mut rules = BTreeSet::new();
        for rule in &self.rule {
            check_id("rule", &rule.id, limits)?;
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
                check_id("path", &path.id, limits)?;
                if !paths.insert(path.id.as_str()) {
                    return Err(format!("{at} appears twice"));
                }
                if path.stage.is_empty() || path.stage.len() > MAX_STAGES {
                    return Err(format!("{at} has 1 to {MAX_STAGES} stages"));
                }
                self.check_stages(&at, &path.stage, limits)?;
            }
        }
        Ok(())
    }

    fn check_stages(&self, at: &str, stages: &[Stage], limits: &Limits) -> Result<(), String> {
        let mut earlier: BTreeSet<&str> = BTreeSet::new();
        for s in stages {
            check_id("stage", &s.id, limits)?;
            let at = format!("{at}, stage {}", s.id);
            if earlier.contains(s.id.as_str()) {
                return Err(format!("{at} appears twice"));
            }
            match &s.reviewer {
                None => {}
                Some(ReviewerRef::Named(n)) if self.reviewers.contains_key(n) => {}
                Some(ReviewerRef::Named(n)) => {
                    return Err(format!("{at}: no reviewer group `{}`", limits.policy_id(n)));
                }
                Some(ReviewerRef::Inline(r)) => {
                    for (k, globs) in r.keys() {
                        check_globs(&format!("{at}: reviewer"), k.as_str(), globs)?;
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
                        limits.policy_id(r)
                    ));
                }
            }
            earlier.insert(&s.id);
        }
        Ok(())
    }

    /// Whether the author's next head needs no second review after the findings in
    /// `receipts`. A sensitive change is read again whatever they are, and so is one whose
    /// risk is not known.
    pub(crate) fn settles(&self, risk: &Fact<String>, receipts: &[Receipt]) -> bool {
        let mut found = receipts.iter().filter(|r| r.verdict != "clean");
        risk.known().is_ok_and(|risk| risk != "sensitive")
            && found.all(|r| !self.repeat_after.contains(&r.worst))
    }

    /// The stages of `rule`, each with its path.
    pub(crate) fn stages<'a>(&'a self, rule: &str) -> impl Iterator<Item = (&'a Path, &'a Stage)> {
        let rule = self.rule.iter().find(|r| r.id == rule);
        rule.into_iter()
            .flat_map(|r| &r.path)
            .flat_map(|p| p.stage.iter().map(move |s| (p, s)))
    }

    /// The reviewer a stage names, resolved.
    pub fn reviewer<'a>(&'a self, stage: &'a Stage) -> Option<&'a Reviewer> {
        match stage.reviewer.as_ref()? {
            ReviewerRef::Named(n) => self.reviewers.get(n),
            ReviewerRef::Inline(r) => Some(r),
        }
    }
}

/// Every place the schema has a table holds a table: `reviewers` and each group, each
/// `rule`, `when`, `path` and `stage`, and an inline `reviewer`.
fn check_shape(top: &Value, limits: &Limits) -> Result<(), String> {
    // Serde can decode structs positionally and null as an absent Option.
    // Reject either before a malformed selector becomes unrestricted.
    fn selectors(v: &Value) -> Result<(), String> {
        let fields = v.as_object().ok_or("expected a selector object")?;
        if fields.values().any(|list| !list.is_array()) {
            return Err("selector requires a list".into());
        }
        Ok(())
    }
    if !top.is_object() {
        return Err("expected review rows as an object".into());
    }
    fn tables<'a>(v: &'a Value, at: &str) -> Result<Vec<&'a Value>, String> {
        match v {
            Value::Array(items) => items
                .iter()
                .map(|i| {
                    i.as_object()
                        .map(|_| i)
                        .ok_or_else(|| format!("{at} holds an entry that is not a table"))
                })
                .collect(),
            _ => Err(format!("{at} is not an array of tables")),
        }
    }
    if let Some(r) = top.get("reviewers") {
        let groups = r.as_object().ok_or("reviewers is not a table")?;
        for (name, g) in groups {
            if !g.is_object() {
                return Err(format!(
                    "reviewers.{} is not a table",
                    limits.policy_id(name)
                ));
            }
            selectors(g)?;
        }
    }
    let Some(rules) = top.get("rule") else {
        return Ok(());
    };
    for rule in tables(rules, "rule")? {
        if rule.get("when").is_some_and(|w| !w.is_object()) {
            return Err("a rule's when is not a table".into());
        }
        if let Some(when) = rule.get("when") {
            selectors(when)?;
        }
        let Some(paths) = rule.get("path") else {
            continue;
        };
        for path in tables(paths, "rule.path")? {
            let Some(stages) = path.get("stage") else {
                continue;
            };
            for stage in tables(stages, "rule.path.stage")? {
                if let Some(r) = stage.get("reviewer") {
                    if !r.is_object() && !r.is_string() {
                        return Err("a stage's reviewer is neither a group name nor a table".into());
                    }
                    if r.is_object() {
                        selectors(r)?;
                    }
                }
                for key in ["main", "train_main"] {
                    if stage.get(key).is_some_and(|v| !v.is_string()) {
                        return Err(format!("{key} must be a string"));
                    }
                }
                for key in ["proof", "carry"] {
                    if let Some(list) = stage.get(key)
                        && !list
                            .as_array()
                            .is_some_and(|a| a.iter().all(Value::is_string))
                    {
                        return Err(format!("{key} must be a string list"));
                    }
                }
            }
        }
    }
    Ok(())
}

/// `*` (any run) and `?` (any one character) over the whole of `text`.
pub fn glob(pattern: &str, text: &str) -> bool {
    fn go(p: &[char], t: &[char]) -> bool {
        // Iterative with one backtrack point: linear in practice, no recursion depth.
        let (mut pi, mut ti) = (0, 0);
        let mut star: Option<(usize, usize)> = None;
        while ti < t.len() {
            match p.get(pi) {
                Some('*') => {
                    star = Some((pi, ti));
                    pi += 1;
                }
                Some(&c) if c == '?' || c == t[ti] => {
                    pi += 1;
                    ti += 1;
                }
                _ => match star {
                    Some((sp, st)) => {
                        pi = sp + 1;
                        ti = st + 1;
                        star = Some((sp, st + 1));
                    }
                    None => return false,
                },
            }
        }
        p[pi..].iter().all(|&c| c == '*')
    }
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    go(&p, &t)
}

/// The dated documents of comment 90732 section 4, for tests here and in the judge.
#[cfg(test)]
pub(crate) const DEC14: &str = include_str!("review_policy/2026-12-14.toml");
#[cfg(test)]
pub(crate) const DEC19: &str = include_str!("review_policy/2026-12-19.toml");

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn both_dated_documents_parse() {
        let p = Policy::parse(DEC19).unwrap();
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
        assert_eq!(other.carry.len(), 4);
        let p = Policy::parse(DEC14).unwrap();
        assert_eq!(
            p.rule[0].when.class.as_deref().unwrap(),
            ["complex", "unknown"]
        );
        assert_eq!(p.rule[0].path.len(), 2);
        assert!(p.rule[0].path[1].stage[1].family_not_in.is_empty());
        assert!(!p.rule[0].path[1].stage[1].writer_family_counts);
    }

    #[test]
    fn repeat_after_is_p1_unless_the_rules_name_others() {
        let read = |list: &str| Policy::parse(&format!("{list}\n{DEC19}")).map(|p| p.repeat_after);
        assert_eq!(read("").unwrap(), [Worst::P1]);
        assert_eq!(read("repeat_after = []").unwrap(), []);
        let both = read("repeat_after = [\"P1\", \"P2\"]").unwrap();
        assert_eq!(both, [Worst::P1, Worst::P2]);
        for bad in ["[\"P4\"]", "\"P1\"", "[1]"] {
            assert!(read(&format!("repeat_after = {bad}")).is_err(), "{bad}");
        }
    }

    /// Section 4: `set` refuses what does not parse, an unknown key, a later or unknown
    /// stage reference and a path with no stage: the document cannot say "no review".
    #[test]
    fn validation_refuses_each_malformed_document() {
        let stage = |extra: &str| {
            format!(
                "[[rule]]\nid = \"r\"\n[[rule.path]]\nid = \"p\"\n[[rule.path.stage]]\nid = \"a\"\nproof = [\"sender\"]\nmain = \"any\"\n{extra}"
            )
        };
        assert!(Policy::parse(&stage("")).is_ok());
        let second = |extra: &str| {
            stage(&format!(
                "[[rule.path.stage]]\nid = \"b\"\nproof = [\"key\"]\nmain = \"current\"\n{extra}"
            ))
        };
        assert!(Policy::parse(&second("after = [\"a\"]\nseat_not_in = [\"stage:a\"]")).is_ok());
        let cases: Vec<(String, &str)> = vec![
            ("".into(), "text must be"),
            ("rule = [".into(), "review policy:"),
            (stage("colour = \"red\""), "unknown field"),
            (stage("train_main = \"unknown\""), "unknown variant"),
            (stage("").replace("main = \"any\"", "main = \"stacked\""), "unknown variant"),
            (stage("writer_family_counts = \"yes\""), "expected a boolean"),
            (format!("bogus = 1\n{}", stage("")), "unknown field"),
            (
                stage("reviewer = { model = [\"x\"], tier = [\"y\"] }"),
                "review policy:",
            ),
            (
                stage("").replace("main = \"any\"", "main = \"anywhere\""),
                "unknown variant `anywhere`",
            ),
            (
                stage("proof = [\"trust\"]").replace("proof = [\"sender\"]\n", ""),
                "review policy:",
            ),
            (
                stage("").replace("proof = [\"sender\"]\n", ""),
                "missing field `proof`",
            ),
            (
                stage("").replace("main = \"any\"\n", ""),
                "missing field `main`",
            ),
            (
                stage("").replace("proof = [\"sender\"]", "proof = []"),
                "proof lists",
            ),
            (stage("after = [\"a\"]"), "not an earlier stage"),
            (stage("seat_not_in = [\"stage:z\"]"), "not an earlier stage"),
            (stage("family_not_in = [\"owners\"]"), "review policy:"),
            (stage("seat_not_in = [\"signers\"]"), "not signers"),
            (second("after = [\"c\"]"), "not an earlier stage"),
            (
                stage("").replace("id = \"a\"", "id = \"b\"")
                    + "[[rule.path.stage]]\nid = \"a\"\nproof = [\"key\"]\nmain = \"any\"\n"
                    + "[[rule.path.stage]]\nid = \"c\"\nproof = [\"key\"]\nmain = \"any\"\nafter = [\"d\"]\n",
                "not an earlier stage",
            ),
            (
                "[[rule]]\nid = \"r\"\n[[rule.path]]\nid = \"p\"\n".into(),
                "has 1 to 8 stages",
            ),
            ("[[rule]]\nid = \"r\"\n".into(), "has 1 to 8 paths"),
            ("[reviewers.x]\nmodel = [\"m\"]\n".into(), "1 to 64 rules"),
            (stage("reviewer = \"nobody\""), "no reviewer group"),
            (stage("reviewer = { model = [] }"), "lists 1 to"),
            (
                stage("")
                    + "[[rule]]\nid = \"r\"\n[[rule.path]]\nid = \"q\"\n[[rule.path.stage]]\nid = \"a\"\nproof = [\"key\"]\nmain = \"any\"\n",
                "appears twice",
            ),
            (
                stage("[[rule.path.stage]]\nid = \"a\"\nproof = [\"key\"]\nmain = \"any\""),
                "appears twice",
            ),
            (
                stage("").replace("id = \"r\"", "id = \"bad id\""),
                "rule id",
            ),
            (
                stage("").replace(
                    "[[rule]]\nid = \"r\"",
                    "[[rule]]\nid = \"r\"\nwhen = { class = [] }",
                ),
                "lists 1 to",
            ),
            (
                stage("").replace(
                    "[[rule]]\nid = \"r\"",
                    "[[rule]]\nid = \"r\"\nwhen = { team = [\"x\"] }",
                ),
                "unknown field",
            ),
            (
                stage("").replace("main = \"any\"", "main = \"any\"\ncarry = [\"guess\"]"),
                "review policy:",
            ),
            // An unknown key at each remaining level: rule, path and reviewer group.
            (
                stage("").replace("[[rule]]\nid = \"r\"", "[[rule]]\nid = \"r\"\nnote = 1"),
                "unknown field",
            ),
            (
                stage("").replace(
                    "[[rule.path]]\nid = \"p\"",
                    "[[rule.path]]\nid = \"p\"\nweight = 1",
                ),
                "unknown field",
            ),
            (
                format!(
                    "[reviewers.g]\nmodel = [\"m\"]\ntier = [\"t\"]\n{}",
                    stage("")
                ),
                "unknown field",
            ),
            // An array where a table belongs is refused, not read positionally.
            (stage("reviewer = []"), "neither a group name nor a table"),
            (
                stage("").replace("[[rule]]\nid = \"r\"", "[[rule]]\nid = \"r\"\nwhen = []"),
                "when is not a table",
            ),
            (format!("reviewers = []\n{}", stage("")), "reviewers is not a table"),
            (format!("[reviewers]\ng = [\"m\"]\n{}", stage("")), "reviewers.g is not a table"),
            ("rule = [[\"r\"]]\n".into(), "not a table"),
            ("[[rule]]\nid = \"r\"\npath = [[\"p\"]]\n".into(), "not a table"),
            (
                "[[rule]]\nid = \"r\"\n[[rule.path]]\nid = \"p\"\nstage = [[\"a\", [\"key\"], \"any\"]]\n".into(),
                "not a table",
            ),
            // Two paths of one rule with one id.
            (
                stage(
                    "[[rule.path]]\nid = \"p\"\n[[rule.path.stage]]\nid = \"a\"\nproof = [\"key\"]\nmain = \"any\"",
                ),
                "path p appears twice",
            ),
        ];
        for (text, want) in cases {
            let e = Policy::parse(&text).expect_err(&text);
            assert!(e.contains(want), "{text}\n=> {e}");
        }
    }

    /// Every place that quotes the rows, at a short and at the default bound.
    #[test]
    fn refused_rows_quote_ids_and_errors_within_their_limits() {
        let short = Limits {
            policy_id_bytes: 16,
            policy_error_bytes: 32,
            ..Limits::default()
        };
        let id = "i".repeat(100);
        let rows = |rule: &str, extra: serde_json::Value| {
            let mut stage = json!({"id":"a","proof":["key"],"main":"any"});
            let more = extra.as_object().unwrap().clone();
            stage.as_object_mut().unwrap().extend(more);
            json!({"rule":[{"id":rule,"path":[{"id":"p","stage":[stage]}]}]})
        };
        for raw in [
            rows(&id, json!({})),
            rows("r", json!({"id":id})),
            rows("r", json!({"reviewer":id})),
            rows("r", json!({"after":[id]})),
            json!({"reviewers":{id.as_str():1}}),
        ] {
            for (limits, whole) in [(&short, 13), (&Limits::default(), 77)] {
                let e = Policy::decode(&raw, limits).unwrap_err();
                let shown = format!("{}…", "i".repeat(whole));
                assert!(e.contains(&shown), "{e}");
                assert!(!e.contains(&"i".repeat(whole + 1)), "{e}");
            }
        }
        let raw = json!({"x".repeat(900):1});
        for (limits, most) in [(&short, 32), (&Limits::default(), 512)] {
            let e = Policy::decode(&raw, limits).unwrap_err();
            let shown = e.strip_prefix("review policy: ").unwrap();
            assert_eq!(shown.len(), most, "{e}");
            assert!(shown.starts_with("unknown field `x"), "{e}");
        }
    }

    #[test]
    fn globs_match_the_whole_text() {
        for (p, t) in [
            ("gemini-*-neon*", "gemini-4-neon"),
            ("gemini-*-neon*", "gemini-4.1-neon-preview"),
            ("gpt-*-sol", "gpt-6.2-sol"),
            ("*", ""),
            ("r?", "r7"),
            ("a*b*c", "aXbYbc"),
        ] {
            assert!(glob(p, t), "{p} {t}");
        }
        for (p, t) in [
            ("gpt-*-sol", "gpt-6.2-solar"),
            ("gemini-*-carbon*", "gpt-6.3-astra"),
            ("r?", "r17"),
            ("", "x"),
            ("gpt", "GPT"),
        ] {
            assert!(!glob(p, t), "{p} {t}");
        }
    }
}

/// Only the retained document can supply a production policy. No deserializer
/// or external struct literal can construct the judge input.
#[derive(Debug, Clone)]
pub struct PolicyDoc {
    pub(crate) flow: Value,
    revision: u64,
    rows: Result<Policy, String>,
    freezes: BTreeMap<String, Option<Time>>,
    /// The control seat with that role, if there is exactly one.
    designer: Option<String>,
}

/// As `control` in units/coordinator/src/dispatch/routing.rs.
fn single_designer(rules: &Value) -> Option<String> {
    let seats = rules["seat"].as_array()?.iter();
    let mut named = seats.filter(|seat| seat["role"] == "designer");
    let name = named.next()?["name"].as_str()?;
    named.next().is_none().then(|| name.to_owned())
}

impl PolicyDoc {
    pub(crate) const RULES: &'static str = "doc.rules.rules";

    /// `limits` bound the text of rows that are refused.
    pub async fn read(hub: &dyn Hub, limits: &Limits) -> Result<Self, String> {
        let current = hub
            .doc_get(Self::RULES)
            .await
            .map_err(|_| "rules unavailable")?
            .ok_or("no rules")?;
        Ok(Self::from_current(hub, &current, limits).await)
    }

    pub(crate) async fn from_current(hub: &dyn Hub, current: &Doc, limits: &Limits) -> Self {
        let kept = hub.doc_get_at(Self::RULES, current.revision).await;
        Self::retained(current, kept.as_ref().ok().and_then(Option::as_ref), limits)
    }

    /// The retained rules as they were at `revision`, if the hub still has them.
    pub async fn read_at(
        hub: &dyn Hub,
        revision: Revision,
        limits: &Limits,
    ) -> Result<Option<Self>, String> {
        let kept = hub
            .doc_get_at(Self::RULES, revision)
            .await
            .map_err(|_| format!("retained rules revision {} is unavailable", revision.0))?;
        Ok(kept.map(|doc| Self::retained(&doc, Some(&doc), limits)))
    }

    /// The live revision alone, to confirm an earlier [Self::read].
    pub(crate) async fn current_revision(hub: &dyn Hub) -> anyhow::Result<Option<u64>> {
        Ok(hub.doc_get(Self::RULES).await?.map(|d| d.revision.0))
    }

    fn retained(current: &Doc, kept: Option<&Doc>, limits: &Limits) -> Self {
        let revision = current.revision.0;
        let mut freezes = BTreeMap::new();
        let mut designer = None;
        let rows = (|| {
            let kept = kept.ok_or("no retained rules revision")?;
            if revision == 0
                || current.name != Self::RULES
                || kept.name != current.name
                || kept.revision != current.revision
                || kept.value != current.value
            {
                return Err("rules differ from retained revision".into());
            }
            if !crate::schema::accepts("doc.rules.v2", &current.value) {
                return Err("invalid rules document".into());
            }
            designer = single_designer(&current.value);
            // As in units/rules/src/validate.rs, check calendar stamps as
            // well as their shape. An invalid end cannot release a freeze.
            if let Some(entries) = current.value["freezes"].as_object() {
                for (repo, row) in entries {
                    if !hub::is_repo(repo) || row["at"].as_str().and_then(parse_stamp).is_none() {
                        return Err("invalid repository freeze".into());
                    }
                    let until = row
                        .get("until")
                        .map(|v| v.as_str().and_then(parse_stamp).ok_or("invalid freeze end"))
                        .transpose()?;
                    freezes.insert(repo.clone(), until);
                }
            }
            Policy::decode(
                current.value.get("review").ok_or("review rows missing")?,
                limits,
            )
        })();
        Self {
            flow: if rows.is_ok() {
                serde_json::json!({
                    "flow":current.value["flow"], "waivers":current.value["waivers"],
                    "lander":current.value["lander"]
                })
            } else {
                Value::Null
            },
            revision,
            rows,
            freezes,
            designer,
        }
    }

    /// Whether these rules leave a repository group its full gate, as `full_train` of
    /// the receiver has it (units/forge/src/receiver/flow.rs). It refuses a v9 mark
    /// where they do not. Without an entry the service settings stand.
    pub(crate) fn full_train(&self, repo: &str) -> bool {
        let lander = &self.flow["lander"];
        let allows = |key: &str, required: Value| match &lander[key] {
            Value::Null => true,
            Value::Object(rows) => {
                let mut named = rows
                    .iter()
                    .filter(|(name, _)| name.eq_ignore_ascii_case(repo));
                let first = named.next();
                named.next().is_none() && first.is_none_or(|(_, value)| *value == required)
            }
            _ => false,
        };
        self.rows.is_ok()
            && allows("train_repositories", true.into())
            && allows("group_proof", "full".into())
    }

    /// Who reads a contract change, by these rules.
    pub(crate) fn designer(&self) -> Option<&str> {
        self.designer.as_deref()
    }

    /// Select once for this judgement, including findings and writer checks.
    /// The retained document itself is never changed.
    pub(crate) fn above_predecessor(mut self) -> Self {
        if let Ok(policy) = &mut self.rows {
            policy.above_predecessor = true;
        }
        self
    }

    // A repository freeze prohibits landing. Dispatch holds cover the
    // start of a seat's turn and do not change the review judgement.
    pub(crate) fn frozen(&self, repo: &str, now: Time) -> bool {
        self.freezes.iter().any(|(name, end)| {
            name.eq_ignore_ascii_case(repo) && end.is_none_or(|until| now < until)
        })
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn rows(&self) -> Result<&Policy, &str> {
        self.rows.as_ref().map_err(String::as_str)
    }

    #[cfg(test)]
    pub(crate) fn fixture(text: &str, revision: u64) -> Self {
        Self {
            revision,
            rows: Policy::parse(text),
            flow: Value::Null,
            freezes: BTreeMap::new(),
            designer: None,
        }
    }
}

#[cfg(test)]
mod retained_tests {
    use super::*;
    use crate::{
        review_facts::{Change, Fact},
        review_judge::{Outcome, judge},
    };
    use hgl_ai_kit::hub::memory::MemoryHub;
    use serde_json::json;

    fn document() -> Doc {
        Doc {
            name: PolicyDoc::RULES.into(),
            revision: Revision(7),
            created: Time::UNIX_EPOCH,
            value: json!({"review":toml::from_str::<toml::Table>(DEC19).unwrap()}),
        }
    }

    fn retained(current: &Doc, kept: Option<&Doc>) -> PolicyDoc {
        PolicyDoc::retained(current, kept, &Limits::default())
    }

    fn rejected(doc: &PolicyDoc) {
        let change = Change {
            repo: Fact::Known("demo".into()),
            authors: Fact::Known(vec!["gpt".into()]),
            contributors: Fact::Known(vec!["author".into()]),
            signers: Fact::Known(vec![]),
            class: Fact::Unknown("missing".into()),
            risk: Fact::Unknown("missing".into()),
            labels: vec![],
            last_finding: Fact::Known(None),
        };
        let j = judge(Ok(doc), &change, &[]);
        assert!(matches!(j.outcome, Outcome::Unreadable(_)), "{j}");
        assert!(
            j.to_string()
                .contains(&format!("policy r{}", doc.revision()))
        );
    }

    /// The receiver's own test has every form of the rows (units/forge).
    #[test]
    fn the_retained_rules_say_whether_a_group_keeps_its_full_gate() {
        let mut d = document();
        assert!(retained(&d, Some(&d)).full_train("demo"));
        let live: Value = serde_json::from_str(include_str!(
            "../../../contracts/rules/doc.rules.v2.examples/ok/lander-live.json"
        ))
        .unwrap();
        d.value["lander"] = live["lander"].clone();
        let rules = retained(&d, Some(&d));
        assert!(rules.full_train("Demo"));
        assert!(!rules.full_train("other"));
        // Rules that were not retained allow nothing.
        assert!(!retained(&d, None).full_train("demo"));
        d.value["lander"]["train_repositories"] = json!({"demo":false});
        assert!(!retained(&d, Some(&d)).full_train("demo"));
    }

    #[test]
    fn retained_json_rejects_positional_or_null_selectors_before_decoding() {
        let d = document();
        assert!(retained(&d, Some(&d)).rows().is_ok());
        for (path, bad) in [
            ("/rule/0/path/0/stage/0/reviewer", json!([])),
            ("/rule/0/path/0/stage/0/reviewer", json!(null)),
            ("/rule/0/path/0/stage/0/reviewer", json!({"model":null})),
            ("/rule/0/path/0/stage/0/reviewer", json!("missing")),
            ("/rule/0/path/0/stage/0/proof", json!([{"bridge":null}])),
            ("/rule/0/path/0/stage", json!([])),
            ("/rule/0/when", json!([])),
            ("/rule/0/when/authors_within", json!(null)),
            ("/reviewers/first", json!([])),
            ("/reviewers/first/model", json!(null)),
            ("/reviewers/first/model", json!([])),
        ] {
            let mut d = d.clone();
            *d.value["review"].pointer_mut(path).unwrap() = bad;
            rejected(&retained(&d, Some(&d)));
        }
    }

    #[test]
    fn malformed_review_contracts_cannot_authorize_a_push() {
        for body in [
            include_str!(
                "../../../contracts/rules/doc.rules.v2.examples/bad/review-invalid-proof.json"
            ),
            include_str!(
                "../../../contracts/rules/doc.rules.v2.examples/bad/review-missing-main.json"
            ),
            include_str!(
                "../../../contracts/rules/doc.rules.v2.examples/bad/review-missing-stage.json"
            ),
        ] {
            let mut d = document();
            d.value = serde_json::from_str(body).unwrap();
            rejected(&retained(&d, Some(&d)));
        }
    }

    #[test]
    fn only_a_single_designer_is_named() {
        let seat = |name: &str, role: &str| json!({"name":name,"role":role,"account":"codex-b","model":"gpt-6.2-sol"});
        let (a, b) = (seat("designer", "designer"), seat("drafts", "designer"));
        let other = seat("arch", "architect");
        for (seats, named) in [
            (json!([]), None),
            (json!([other]), None),
            (json!([other, a]), Some("designer")),
            (json!([b]), Some("drafts")),
            (json!([a, b]), None),
        ] {
            let mut d = document();
            d.value["seat"] = seats;
            let read = retained(&d, Some(&d));
            assert!(read.rows().is_ok(), "{:?}", read.rows());
            assert_eq!(read.designer(), named);
        }
        assert_eq!(retained(&document(), None).designer(), None);
    }

    #[test]
    fn judgement_rechecks_revision_stages_and_groups() {
        let p = Policy::parse(DEC19).unwrap();
        rejected(&PolicyDoc {
            flow: Value::Null,
            revision: 0,
            rows: Ok(p.clone()),
            freezes: BTreeMap::new(),
            designer: None,
        });
        let mut missing = p.clone();
        missing.reviewers.clear();
        rejected(&PolicyDoc {
            flow: Value::Null,
            revision: 1,
            rows: Ok(missing),
            freezes: BTreeMap::new(),
            designer: None,
        });
        let mut empty = p;
        empty.rule[0].path[0].stage.clear();
        rejected(&PolicyDoc {
            flow: Value::Null,
            revision: 1,
            rows: Ok(empty),
            freezes: BTreeMap::new(),
            designer: None,
        });
    }

    #[test]
    fn retained_revision_must_match_whole_rules_document_name_and_revision() {
        let d = document();
        rejected(&retained(&d, None));
        for change in [
            |k: &mut Doc| k.revision = Revision(6),
            |k: &mut Doc| k.name = "doc.rules.other".into(),
            |k: &mut Doc| k.value["holds"] = json!([]),
        ] {
            let mut kept = d.clone();
            change(&mut kept);
            rejected(&retained(&d, Some(&kept)));
        }
    }

    #[test]
    fn repository_freezes_are_checked_at_the_retained_revision() {
        let mut d = document();
        let now = parse_stamp("20261218T090000Z").unwrap();
        let row = json!({"at":"20261218T080000Z","by":"owner","reason":"release"});
        d.value["freezes"] = json!({"Demo":row,"demo-extra":row});
        d.value["freezes"]["Demo"]["until"] = json!("20261218T090000Z");
        let policy = retained(&d, Some(&d));
        assert!(policy.rows().is_ok());
        assert!(policy.frozen("demo", now - chrono::Duration::nanoseconds(1)));
        assert!(!policy.frozen("demo", now));
        assert!(!policy.frozen("other", now));
        assert!(policy.frozen("demo-extra", now + chrono::Duration::days(1)));
        let mut stale = d.clone();
        stale.value["freezes"] = json!({});
        rejected(&retained(&d, Some(&stale)));
        for key in ["at", "until"] {
            for bad in [Value::Null, json!("20260230T090000Z")] {
                let mut invalid = d.clone();
                invalid.value["freezes"]["Demo"][key] = bad;
                rejected(&retained(&invalid, Some(&invalid)));
            }
        }
    }

    #[tokio::test]
    async fn only_public_rules_revisions_are_needed() {
        let (hub, _) = MemoryHub::scripted();
        let reader = hub.connect("lander");
        assert!(PolicyDoc::read(&reader, &Limits::default()).await.is_err());
        let writer = hub.connect("rules");
        let rev = writer
            .doc_create(PolicyDoc::RULES, document().value)
            .await
            .unwrap();
        let doc = PolicyDoc::read(&reader, &Limits::default()).await.unwrap();
        assert_eq!(doc.revision(), rev.0);
        assert!(doc.rows().is_ok());
        writer
            .doc_update(PolicyDoc::RULES, json!({}), rev)
            .await
            .unwrap();
        rejected(&PolicyDoc::read(&reader, &Limits::default()).await.unwrap());
    }
}
