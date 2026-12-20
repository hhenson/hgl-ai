//! The review policy: which review receipts let a change land, as one versioned hub
//! document (hgl-ai#2526, comment 90732 sections 2-4). `review.policy` holds the current
//! revision; `review.policy.r<N>` keeps every revision unchanged. The envelope has the
//! shape of `controller.runbook` ([`crate::runbook`]); its `text` is TOML, parsed into a
//! [`Policy`] that [`crate::review_judge`] applies. No rule, family or model lives in code.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

pub use crate::review_facts::{Carry, Proof};

/// The key of the current revision.
pub const KEY: &str = "review.policy";
/// The keys of its history (and its write fence), which only the runbook's writer writes.
pub const KEYS: &str = "review.policy.>";
/// The marker every guarded write publishes first (see `Bus::runbook_cas`).
pub const FENCE: &str = "review.policy.fence";
/// Longest document text.
pub const MAX_TEXT: usize = 32 << 10;
/// Longest author, reason and thread.
pub const MAX_FIELD: usize = 512;
/// Longest rule, path, stage or reviewer-group id.
pub const MAX_ID: usize = 64;
/// Most rules, paths per rule, stages per path and globs per list.
pub const MAX_RULES: usize = 64;
pub const MAX_PATHS: usize = 8;
pub const MAX_STAGES: usize = 8;
pub const MAX_GLOBS: usize = 32;
/// Longest glob.
pub const MAX_GLOB: usize = 128;

/// The key of revision `n`'s history entry.
pub fn revision_key(n: u64) -> String {
    format!("{KEY}.r{n}")
}

/// The revision a history key names, if it is one.
pub fn key_revision(key: &str) -> Option<u64> {
    let n = key.strip_prefix(KEY)?.strip_prefix(".r")?;
    (!n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit()))
        .then(|| n.parse().ok())
        .flatten()
        .filter(|&n| n > 0)
}

/// Whether `key` is one the guarded write may write: the current key or a history key.
pub fn is_write_key(key: &str) -> bool {
    key == KEY || key_revision(key).is_some()
}

/// One revision of the policy as stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyDoc {
    pub v: u32,
    /// 1, 2, 3, …; one more than the revision it replaced.
    pub revision: u64,
    /// UTC stamp of the write (`YYYYMMDDTHHMMSSZ`).
    pub date: String,
    /// The writing seat or handle.
    pub author: String,
    pub reason: String,
    /// The owner thread the change answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<String>,
    /// The policy, TOML ([`Policy`]).
    pub text: String,
}

fn one_line(name: &str, value: &str) -> Result<(), String> {
    if value.trim().is_empty() || value.len() > MAX_FIELD || value.chars().any(char::is_control) {
        return Err(format!(
            "review policy: {name} must be one line of 1 to {MAX_FIELD} bytes"
        ));
    }
    Ok(())
}

impl PolicyDoc {
    /// The envelope's fields and the policy text, which must parse and validate.
    pub fn validate(&self) -> Result<(), String> {
        if self.v != 1 {
            return Err(format!("review policy: unknown version {}", self.v));
        }
        if self.revision == 0 {
            return Err("review policy: revision starts at 1".into());
        }
        crate::check_stamp(&self.date).map_err(|_| "review policy: date is not a UTC stamp")?;
        one_line("author", &self.author)?;
        one_line("reason", &self.reason)?;
        if let Some(t) = &self.thread {
            one_line("thread", t)?;
        }
        self.policy().map(|_| ())
    }

    /// The parsed and validated policy text.
    pub fn policy(&self) -> Result<Policy, String> {
        Policy::parse(&self.text)
    }

    /// Parse and validate a stored value.
    pub fn parse(value: &str) -> Result<Self, String> {
        let d: Self = serde_json::from_str(value).map_err(|e| format!("review policy: {e}"))?;
        d.validate()?;
        Ok(d)
    }

    /// Parse a value stored at `key`: a history key's document must carry the revision
    /// the key names (an archive `r<N>` holding any other revision is unreadable).
    pub fn parse_at(value: &str, key: &str) -> Result<Self, String> {
        let d = Self::parse(value)?;
        if key == KEY {
            return Ok(d);
        }
        // Any other key is a history key naming a revision (1, 2, …), and holds it.
        let Some(n) = key_revision(key) else {
            return Err(format!("{key} is not a review policy history key"));
        };
        if d.revision != n {
            return Err(format!("{key} holds revision {}, not {n}", d.revision));
        }
        Ok(d)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("a review policy serializes")
    }
}

/// The policy in force (section 5, step 1): the current value, only when it parses and
/// equals its archive `r<N>`. `archive` reads a history key's value.
pub fn served(
    current: Option<&str>,
    archive: impl FnOnce(&str) -> Option<String>,
) -> Result<PolicyDoc, String> {
    let current = current.ok_or("no review policy")?;
    let doc = PolicyDoc::parse(current)?;
    let key = revision_key(doc.revision);
    let Some(kept) = archive(&key) else {
        return Err(format!("{KEY} revision {} has no archive", doc.revision));
    };
    if PolicyDoc::parse_at(&kept, &key)? != doc {
        return Err(format!(
            "{KEY} revision {} differs from {key}",
            doc.revision
        ));
    }
    Ok(doc)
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

impl MainNeed {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Any => "any",
            Self::Disjoint => "disjoint",
            Self::Current => "current",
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
    /// Parse `text` and validate it: refuses TOML that does not parse, an unknown key, a
    /// reference to an unknown reviewer group or a stage that is not earlier in its path,
    /// a rule with no path and a path with no stage. So no document says "no review".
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
        let bad = |e: String| format!("review policy: {}", crate::redact::single_line(&e, 512));
        let table: toml::Table = toml::from_str(text).map_err(|e| bad(e.to_string()))?;
        // Serde would read an array in a table's place positionally (`reviewer = []` as a
        // reviewer accepting anyone, `when = []` as no condition): refuse it first.
        check_shape(&table).map_err(|e| format!("review policy: {e}"))?;
        let p = Self::deserialize(toml::Value::Table(table)).map_err(|e| bad(e.to_string()))?;
        p.validate().map_err(|e| format!("review policy: {e}"))?;
        Ok(p)
    }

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
fn check_shape(top: &toml::Table) -> Result<(), String> {
    use toml::Value;
    fn tables<'a>(v: &'a Value, at: &str) -> Result<Vec<&'a toml::Table>, String> {
        match v {
            Value::Array(items) => items
                .iter()
                .map(|i| {
                    i.as_table()
                        .ok_or_else(|| format!("{at} holds an entry that is not a table"))
                })
                .collect(),
            _ => Err(format!("{at} is not an array of tables")),
        }
    }
    if let Some(r) = top.get("reviewers") {
        let groups = r.as_table().ok_or("reviewers is not a table")?;
        for (name, g) in groups {
            if !g.is_table() {
                return Err(format!(
                    "reviewers.{} is not a table",
                    crate::redact::single_line(name, 80)
                ));
            }
        }
    }
    let Some(rules) = top.get("rule") else {
        return Ok(());
    };
    for rule in tables(rules, "rule")? {
        if rule.get("when").is_some_and(|w| !w.is_table()) {
            return Err("a rule's when is not a table".into());
        }
        let Some(paths) = rule.get("path") else {
            continue;
        };
        for path in tables(paths, "rule.path")? {
            let Some(stages) = path.get("stage") else {
                continue;
            };
            for stage in tables(stages, "rule.path.stage")? {
                if stage
                    .get("reviewer")
                    .is_some_and(|r| !r.is_table() && !r.is_str())
                {
                    return Err("a stage's reviewer is neither a group name nor a table".into());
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

    fn doc(text: &str) -> PolicyDoc {
        PolicyDoc {
            v: 1,
            revision: 2,
            date: "20261219T120000Z".into(),
            author: "owner".into(),
            reason: "Carbon final for GPT-only work".into(),
            thread: Some("q-2526".into()),
            text: text.into(),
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

    #[test]
    fn a_document_round_trips_and_rejects_bad_fields() {
        let d = doc(DEC19);
        assert_eq!(PolicyDoc::parse(&d.to_json()).unwrap(), d);
        let mut no_thread = doc(DEC19);
        no_thread.thread = None;
        assert!(!no_thread.to_json().contains("thread"));
        assert_eq!(PolicyDoc::parse(&no_thread.to_json()).unwrap(), no_thread);
        let bad: [fn(&mut PolicyDoc); 8] = [
            |d| d.v = 2,
            |d| d.revision = 0,
            |d| d.date = "2026-12-19".into(),
            |d| d.author = " ".into(),
            |d| d.reason = "a\nb".into(),
            |d| d.thread = Some(String::new()),
            |d| d.text = "x".repeat(MAX_TEXT + 1),
            |d| d.text = "not = [toml".into(),
        ];
        for f in bad {
            let mut d = doc(DEC19);
            f(&mut d);
            assert!(PolicyDoc::parse(&d.to_json()).is_err(), "{d:?}");
        }
        let mut extra: serde_json::Value = serde_json::from_str(&doc(DEC19).to_json()).unwrap();
        extra["extra"] = 1.into();
        assert!(PolicyDoc::parse(&extra.to_string()).is_err());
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
    fn the_policy_in_force_equals_its_archive() {
        let d = doc(DEC19);
        let v = d.to_json();
        let at = |k: &str, value: &str| {
            let (k, value) = (k.to_string(), value.to_string());
            move |key: &str| (key == k).then_some(value)
        };
        assert_eq!(served(Some(&v), at("review.policy.r2", &v)).unwrap(), d);
        assert!(served(None, at("review.policy.r2", &v)).is_err());
        assert!(
            served(Some(&v), |_| None)
                .unwrap_err()
                .contains("no archive")
        );
        let mut other = d.clone();
        other.reason = "rewritten".into();
        let e = served(Some(&v), at("review.policy.r2", &other.to_json())).unwrap_err();
        assert!(e.contains("differs"), "{e}");
        assert!(served(Some("{}"), at("review.policy.r2", &v)).is_err());
        assert!(served(Some(&v), at("review.policy.r2", "junk")).is_err());
    }

    /// r18 P2-4: an archive key holding another revision's envelope is unreadable.
    #[test]
    fn a_history_key_must_hold_its_own_revision() {
        let mut d = doc(DEC19);
        d.revision = 3;
        let v = d.to_json();
        assert_eq!(PolicyDoc::parse_at(&v, "review.policy.r3").unwrap(), d);
        assert_eq!(PolicyDoc::parse_at(&v, KEY).unwrap(), d);
        let e = PolicyDoc::parse_at(&v, "review.policy.r2").unwrap_err();
        assert_eq!(e, "review.policy.r2 holds revision 3, not 2");
        // No revision 0 or other key: a revision 1 envelope there is still unreadable.
        d.revision = 1;
        let v = d.to_json();
        for key in [
            "review.policy.r0",
            "review.policy.r01",
            "review.policy.fence",
        ] {
            assert_eq!(
                PolicyDoc::parse_at(&v, key).unwrap_err(),
                format!("{key} is not a review policy history key")
            );
        }
    }

    #[test]
    fn history_keys_name_their_revision() {
        assert_eq!(revision_key(7), "review.policy.r7");
        assert_eq!(key_revision("review.policy.r7"), Some(7));
        assert!(is_write_key(KEY) && is_write_key("review.policy.r1"));
        for bad in [
            "review.policy",
            "review.policy.r",
            "review.policy.r0",
            "review.policy.r07",
            "review.policy.fence",
            "review.policyr7",
        ] {
            assert_eq!(key_revision(bad), None, "{bad}");
        }
        assert!(!is_write_key(FENCE) && !is_write_key("review.decision.hgl-ai.7"));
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
