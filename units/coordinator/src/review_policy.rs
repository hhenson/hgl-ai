//! Review rows judged at a retained rules revision. Only tests load TOML fixtures.

use std::collections::{BTreeMap, BTreeSet};

use hgl_ai_kit::{Doc, Hub, Revision};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Tuning;

pub use crate::review_facts::{Carry, Proof};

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
        match self {
            Self::Any => "any",
            Self::Disjoint => "disjoint",
            Self::Current => "current",
        }
    }
}

/// Only the lander can judge a stage above a train predecessor. Keep this
/// list separate so `stacked` cannot be used for a published-main review.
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

impl Stage {
    /// The role of the worker that reviews at this place of a path.
    pub fn role(&self, index: usize) -> String {
        if index == 0 {
            "review".into()
        } else {
            format!("review-{}", self.id)
        }
    }

    /// Whether a family that wrote the change can take the stage: `family_not_in`
    /// still excludes what it names.
    fn takes_writers(&self) -> bool {
        self.writer_family_counts
            && !self
                .family_not_in
                .iter()
                .any(|e| matches!(e, Exclusion::Authors | Exclusion::Contributors))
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

impl Rule {
    /// Whether a family that wrote the change can take some stage.
    pub(crate) fn takes_writers(&self) -> bool {
        self.path
            .iter()
            .flat_map(|p| &p.stage)
            .any(Stage::takes_writers)
    }
}

/// The worst finding of a receipt, as its reviewer states it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Severity {
    P1,
    P2,
    P3,
}

/// Whether the head after findings is reviewed again, by the worst of them. One that
/// the receipt does not state counts as P1.
pub(crate) fn repeats(policy: Option<&Policy>, worst: Option<Severity>) -> bool {
    let listed = policy.and_then(|p| p.repeat_after.as_deref());
    let listed = listed.unwrap_or(&[Severity::P1]);
    listed.contains(&worst.unwrap_or(Severity::P1))
}

/// The parsed policy text. The first rule whose `when` matches is the rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    /// The worst findings after which the next head is reviewed again. Absent: P1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat_after: Option<Vec<Severity>>,
    #[serde(default)]
    pub reviewers: BTreeMap<String, Reviewer>,
    #[serde(default)]
    pub rule: Vec<Rule>,
}

/// Why review rows are refused. What it quotes from them stays whole and is cut
/// only when shown, by the bounds in force then.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault {
    before: String,
    quoted: Option<Quoted>,
    after: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Quoted {
    /// A rule, path, stage or reviewer-group id.
    Id(String),
    /// The decoder's error, which can hold any text of the rows.
    Error(String),
}

impl Fault {
    fn new(before: String, quoted: Quoted, after: impl Into<String>) -> Self {
        Self {
            before,
            quoted: Some(quoted),
            after: after.into(),
        }
    }

    fn within(mut self, before: &str) -> Self {
        self.before.insert_str(0, before);
        self
    }

    pub fn text(&self, t: &Tuning) -> String {
        let quoted = match &self.quoted {
            None => String::new(),
            Some(Quoted::Id(id)) => crate::redact::single_line(id, t.policy_id_bytes),
            Some(Quoted::Error(e)) => crate::redact::single_line(e, t.policy_error_bytes),
        };
        format!("{}{quoted}{}", self.before, self.after)
    }
}

impl From<String> for Fault {
    fn from(before: String) -> Self {
        Self {
            before,
            quoted: None,
            after: String::new(),
        }
    }
}

impl From<&str> for Fault {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

pub(crate) fn check_id(what: &str, id: &str) -> Result<(), Fault> {
    let ok = !id.is_empty()
        && id.len() <= MAX_ID
        && id.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.');
    if ok {
        Ok(())
    } else {
        Err(Fault::new(
            format!("{what} id `"),
            Quoted::Id(id.into()),
            format!("` is not 1 to {MAX_ID} of [A-Za-z0-9._-], starting alphanumeric"),
        ))
    }
}

pub(crate) fn check_globs(at: &str, key: &str, globs: &[String]) -> Result<(), String> {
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

fn undecoded(e: &dyn std::error::Error) -> Fault {
    Fault::new("review policy: ".into(), Quoted::Error(e.to_string()), "")
}

impl Policy {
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
        let shown = |f: Fault| f.text(&Tuning::default());
        let table: toml::Table = toml::from_str(text).map_err(|e| shown(undecoded(&e)))?;
        let raw = serde_json::to_value(table).map_err(|e| shown(undecoded(&e)))?;
        Self::decode(&raw).map_err(shown)
    }

    pub(crate) fn decode(raw: &Value) -> Result<Self, Fault> {
        check_shape(raw).map_err(|f| f.within("review policy: "))?;
        let p = Self::deserialize(raw).map_err(|e| undecoded(&e))?;
        p.validate().map_err(|f| f.within("review policy: "))?;
        Ok(p)
    }

    pub fn validate(&self) -> Result<(), Fault> {
        for (name, r) in &self.reviewers {
            check_id("reviewer group", name)?;
            for (k, globs) in r.keys() {
                check_globs(&format!("reviewers.{name}"), k, globs)?;
            }
        }
        if self.rule.is_empty() || self.rule.len() > MAX_RULES {
            return Err(format!("the policy has 1 to {MAX_RULES} rules").into());
        }
        let mut rules = BTreeSet::new();
        for rule in &self.rule {
            check_id("rule", &rule.id)?;
            if !rules.insert(rule.id.as_str()) {
                return Err(format!("rule {} appears twice", rule.id).into());
            }
            for (k, globs) in rule.when.keys() {
                check_globs(&format!("rule {}: when", rule.id), k, globs)?;
            }
            if rule.path.is_empty() || rule.path.len() > MAX_PATHS {
                return Err(format!("rule {} has 1 to {MAX_PATHS} paths", rule.id).into());
            }
            let mut paths = BTreeSet::new();
            for path in &rule.path {
                let at = format!("rule {}, path {}", rule.id, path.id);
                check_id("path", &path.id)?;
                if !paths.insert(path.id.as_str()) {
                    return Err(format!("{at} appears twice").into());
                }
                if path.stage.is_empty() || path.stage.len() > MAX_STAGES {
                    return Err(format!("{at} has 1 to {MAX_STAGES} stages").into());
                }
                self.check_stages(&at, &path.stage)?;
            }
        }
        Ok(())
    }

    fn check_stages(&self, at: &str, stages: &[Stage]) -> Result<(), Fault> {
        let mut earlier: BTreeSet<&str> = BTreeSet::new();
        for s in stages {
            check_id("stage", &s.id)?;
            let at = format!("{at}, stage {}", s.id);
            if earlier.contains(s.id.as_str()) {
                return Err(format!("{at} appears twice").into());
            }
            match &s.reviewer {
                None => {}
                Some(ReviewerRef::Named(n)) if self.reviewers.contains_key(n) => {}
                Some(ReviewerRef::Named(n)) => {
                    return Err(Fault::new(
                        format!("{at}: no reviewer group `"),
                        Quoted::Id(n.clone()),
                        "`",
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
                )
                .into());
            }
            // Authors and signers are families: no seat is recorded for them.
            if let Some(e) = s
                .seat_not_in
                .iter()
                .find(|e| matches!(e, Exclusion::Authors | Exclusion::Signers))
            {
                return Err(
                    format!("{at}: seat_not_in names contributors or stage:<id>, not {e}").into(),
                );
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
                    return Err(Fault::new(
                        format!("{at}: `"),
                        Quoted::Id(r.into()),
                        "` is not an earlier stage of its path",
                    ));
                }
            }
            earlier.insert(&s.id);
        }
        Ok(())
    }

    /// Whether a rule that can apply, `rules`, lets a family that wrote the change
    /// review in this role. `None`: no stage of a rule has the role.
    pub(crate) fn writers_in_role(
        &self,
        rules: &[&Rule],
        role: &str,
        family: &str,
        model: &str,
    ) -> Option<bool> {
        let mut found = None;
        for rule in rules {
            let mut stages = rule
                .path
                .iter()
                .flat_map(|p| p.stage.iter().enumerate())
                .filter(|(i, s)| s.role(*i) == role)
                .map(|(_, s)| s)
                .peekable();
            if stages.peek().is_none() {
                continue;
            }
            let takes = stages.any(|s| {
                s.takes_writers()
                    && self.reviewer(s).is_none_or(|who| {
                        who.keys().all(|(key, globs)| {
                            let given = match key {
                                "family" => family,
                                "model" => model,
                                // The judge has these facts, once there is a receipt.
                                _ => return true,
                            };
                            globs.iter().any(|g| glob(g, given))
                        })
                    })
            });
            found = Some(found.unwrap_or(true) && takes);
        }
        found
    }

    /// The stages at which a reviewer of the writer's family counts.
    pub(crate) fn writer_stages(&self) -> Vec<String> {
        let mut found = Vec::new();
        for rule in &self.rule {
            for path in &rule.path {
                for s in path.stage.iter().filter(|s| s.takes_writers()) {
                    found.push(format!("{}/{}/{}", rule.id, path.id, s.id));
                }
            }
        }
        found
    }

    /// The reviewer a stage names, resolved.
    pub fn reviewer<'a>(&'a self, stage: &'a Stage) -> Option<&'a Reviewer> {
        match stage.reviewer.as_ref()? {
            ReviewerRef::Named(n) => self.reviewers.get(n),
            ReviewerRef::Inline(r) => Some(r),
        }
    }

    /// Whether this stage takes a receipt by its effort.
    pub fn needs_effort(&self, stage: &Stage) -> bool {
        self.reviewer(stage).is_some_and(|r| r.effort.is_some())
    }

    /// Whether some stage that a worker of this role reviews does.
    pub fn role_needs_effort(&self, role: &str) -> bool {
        let paths = self.rule.iter().flat_map(|r| &r.path);
        let mut stages = paths.flat_map(|p| p.stage.iter().enumerate());
        stages.any(|(n, stage)| stage.role(n) == role && self.needs_effort(stage))
    }
}

/// Every place the schema has a table holds a table: `reviewers` and each group, each
/// `rule`, `when`, `path` and `stage`, and an inline `reviewer`.
fn check_shape(top: &Value) -> Result<(), Fault> {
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
    if top.get("repeat_after").is_some_and(|v| !v.is_array()) {
        return Err("repeat_after is not a list".into());
    }
    if let Some(r) = top.get("reviewers") {
        let groups = r.as_object().ok_or("reviewers is not a table")?;
        for (name, g) in groups {
            if !g.is_object() {
                return Err(Fault::new(
                    "reviewers.".into(),
                    Quoted::Id(name.clone()),
                    " is not a table",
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
                        return Err(format!("{key} must be a string").into());
                    }
                }
                for key in ["proof", "carry"] {
                    if let Some(list) = stage.get(key)
                        && !list
                            .as_array()
                            .is_some_and(|a| a.iter().all(Value::is_string))
                    {
                        return Err(format!("{key} must be a string list").into());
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
    fn train_main_is_optional_and_cannot_replace_main() {
        let decode = |stage: &Value| {
            let raw = json!({"rule":[{"id":"r","path":[{"id":"p","stage":[stage]}]}]});
            Policy::decode(&raw).map(|p| p.rule[0].path[0].stage[0].clone())
        };
        let mut stage = json!({"id":"s","proof":["bridge"],"main":"current"});
        let old = decode(&stage).unwrap();
        assert_eq!(old.train_main, None);
        assert!(
            serde_json::to_value(old)
                .unwrap()
                .get("train_main")
                .is_none()
        );
        for need in ["stacked", "current", "disjoint", "any"] {
            stage["train_main"] = need.into();
            let s = decode(&stage).unwrap();
            assert_eq!(s.main, MainNeed::Current);
            assert_eq!(serde_json::to_value(s).unwrap()["train_main"], need);
        }
        for bad in [Value::Null, "unknown".into(), json!({"any":null})] {
            stage["train_main"] = bad;
            assert!(decode(&stage).is_err());
        }
        stage["train_main"] = "stacked".into();
        stage["main"] = "stacked".into();
        assert!(decode(&stage).is_err());
        stage.as_object_mut().unwrap().remove("main");
        assert!(decode(&stage).is_err());
    }

    #[test]
    fn repeat_after_lists_the_findings_that_are_read_again() {
        use Severity::{P1, P2, P3};
        let stage = json!({"id":"s","proof":["bridge"],"main":"any"});
        let mut raw = json!({"rule":[{"id":"r","path":[{"id":"p","stage":[stage]}]}]});
        let again = |policy: Option<&Policy>| {
            [None, Some(P1), Some(P2), Some(P3)].map(|worst| repeats(policy, worst))
        };
        let absent = Policy::decode(&raw).unwrap();
        assert_eq!(again(Some(&absent)), [true, true, false, false]);
        assert_eq!(again(None), [true, true, false, false]);
        let absent = serde_json::to_value(absent).unwrap();
        assert!(absent.get("repeat_after").is_none());
        for (list, want) in [
            (json!([]), [false; 4]),
            (json!(["P1"]), [true, true, false, false]),
            (json!(["P2"]), [false, false, true, false]),
            (json!(["P1", "P2", "P3"]), [true; 4]),
        ] {
            raw["repeat_after"] = list;
            let policy = Policy::decode(&raw).unwrap();
            assert_eq!(again(Some(&policy)), want, "{raw}");
        }
        for bad in [Value::Null, json!("P1"), json!(["P4"]), json!([null])] {
            raw["repeat_after"] = bad;
            assert!(Policy::decode(&raw).is_err(), "{raw}");
        }
    }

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
#[derive(Debug)]
pub struct PolicyDoc {
    revision: u64,
    rows: Result<Policy, Fault>,
}

impl PolicyDoc {
    const RULES: &'static str = "doc.rules.rules";

    pub async fn read(hub: &dyn Hub) -> Result<Self, String> {
        let current = hub
            .doc_get(Self::RULES)
            .await
            .map_err(|_| "rules unavailable")?
            .ok_or("no rules")?;
        Self::verified(hub, &current)
            .await
            .map_err(|e| format!("{e:#}"))
    }

    pub(crate) async fn verified(hub: &dyn Hub, current: &Doc) -> anyhow::Result<Self> {
        let kept = Self::revision_doc(hub, current.revision).await?;
        Ok(Self::retained(current, kept.as_ref()))
    }

    async fn revision_doc(hub: &dyn Hub, revision: Revision) -> anyhow::Result<Option<Doc>> {
        use anyhow::Context;
        hub.doc_get_at(Self::RULES, revision)
            .await
            .with_context(|| format!("{} revision {}", Self::RULES, revision.0))
    }

    /// The rules as they were at this revision, if the hub still gives them.
    pub async fn read_at(hub: &dyn Hub, revision: Revision) -> Result<Option<Self>, String> {
        Self::read_at_hub(hub, revision)
            .await
            .map_err(|e| format!("{e:#}"))
    }

    pub(crate) async fn read_at_hub(
        hub: &dyn Hub,
        revision: Revision,
    ) -> anyhow::Result<Option<Self>> {
        let kept = Self::revision_doc(hub, revision).await?;
        Ok(kept.map(|doc| Self::retained(&doc, Some(&doc))))
    }

    fn retained(current: &Doc, kept: Option<&Doc>) -> Self {
        let revision = current.revision.0;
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
            Policy::decode(current.value.get("review").ok_or("review rows missing")?)
        })();
        Self { revision, rows }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn rows(&self) -> Result<&Policy, &Fault> {
        self.rows.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn fixture(text: &str, revision: u64) -> Self {
        Self {
            revision,
            rows: Policy::parse(text).map_err(Fault::from),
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
    use hgl_ai_kit::{Revision, Time, hub::memory::MemoryHub};
    use serde_json::json;

    fn document() -> Doc {
        Doc {
            name: PolicyDoc::RULES.into(),
            revision: Revision(7),
            created: Time::UNIX_EPOCH,
            value: json!({"review":toml::from_str::<toml::Table>(DEC19).unwrap()}),
        }
    }

    fn rejected(doc: &PolicyDoc) {
        let change = Change {
            labels: None,
            repo: Fact::Known("demo".into()),
            authors: Fact::Known(vec!["gpt".into()]),
            contributors: Fact::Known(vec!["author".into()]),
            signers: Fact::Known(vec![]),
            class: Fact::Unknown("missing".into()),
            risk: Fact::Unknown("missing".into()),
            last_finding: Fact::Known(None),
        };
        let j = judge(Ok(doc), &change, &[], &crate::Tuning::default());
        assert!(matches!(j.outcome, Outcome::Unreadable(_)), "{j}");
        assert!(
            j.to_string()
                .contains(&format!("policy r{}", doc.revision()))
        );
    }

    #[test]
    fn retained_json_rejects_positional_or_null_selectors_before_decoding() {
        let d = document();
        assert!(PolicyDoc::retained(&d, Some(&d)).rows().is_ok());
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
            rejected(&PolicyDoc::retained(&d, Some(&d)));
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
            rejected(&PolicyDoc::retained(&d, Some(&d)));
        }
    }

    #[test]
    fn judgement_rechecks_revision_stages_and_groups() {
        let p = Policy::parse(DEC19).unwrap();
        rejected(&PolicyDoc {
            revision: 0,
            rows: Ok(p.clone()),
        });
        let mut missing = p.clone();
        missing.reviewers.clear();
        rejected(&PolicyDoc {
            revision: 1,
            rows: Ok(missing),
        });
        let mut empty = p;
        empty.rule[0].path[0].stage.clear();
        rejected(&PolicyDoc {
            revision: 1,
            rows: Ok(empty),
        });
    }

    #[test]
    fn retained_revision_must_match_whole_rules_document_name_and_revision() {
        let d = document();
        rejected(&PolicyDoc::retained(&d, None));
        for change in [
            |k: &mut Doc| k.revision = Revision(6),
            |k: &mut Doc| k.name = "doc.rules.other".into(),
            |k: &mut Doc| k.value["holds"] = json!([]),
        ] {
            let mut kept = d.clone();
            change(&mut kept);
            rejected(&PolicyDoc::retained(&d, Some(&kept)));
        }
    }

    #[tokio::test]
    async fn only_public_rules_revisions_are_needed() {
        let (hub, _) = MemoryHub::scripted();
        let reader = hub.connect("coordinator");
        assert!(PolicyDoc::read(&reader).await.is_err());
        let writer = hub.connect("rules");
        let rev = writer
            .doc_create(PolicyDoc::RULES, document().value)
            .await
            .unwrap();
        let doc = PolicyDoc::read(&reader).await.unwrap();
        assert_eq!(doc.revision(), rev.0);
        assert!(doc.rows().is_ok());
        writer
            .doc_update(PolicyDoc::RULES, json!({}), rev)
            .await
            .unwrap();
        rejected(&PolicyDoc::read(&reader).await.unwrap());
    }
}
