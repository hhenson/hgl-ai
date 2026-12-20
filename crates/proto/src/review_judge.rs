//! The judge (hgl-ai#2526, comment 90732 section 5): `judge(policy, change, receipts)`,
//! a pure function of the policy in force and the facts ([`crate::review_facts`]). No I/O,
//! no bus or forge type, and no family, model, runtime or rule in code: the document names
//! them all. Code keeps one behaviour of its own: an unknown fact never satisfies a
//! condition that names it, and an unreadable policy is `missing`. In `when`, a rule with
//! a false condition does not match; with none false and one on an unknown fact, judging
//! stops there (comment 90777, point 1) unless the document lists `unknown` for `class` or
//! `risk`.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::redact::single_line;
use crate::review_facts::{Carry, Change, Fact, MainFact, Proof, ProofFact, Receipt};
use crate::review_policy::{Exclusion, MainNeed, Path, Policy, PolicyDoc, Rule, Stage, When, glob};

/// The most stage assignments one path's search tries before it gives up as missing.
pub const SEARCH_LIMIT: usize = 100_000;

/// Recorded text bound in a judgement line.
const SHOWN: usize = 128;

/// The receipt that took a stage: what the decision record keeps of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Taken {
    pub stage: String,
    pub seq: u64,
    pub seat: String,
    pub family: String,
    pub model: String,
    pub proof: Proof,
    pub carry: Carry,
}

/// A receipt that took no stage, and the first fact it failed on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    pub seq: u64,
    pub seat: String,
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Holds {
        rule: String,
        path: String,
        stages: Vec<Taken>,
    },
    /// No policy in force.
    Unreadable(String),
    /// No rule's `when` matches; each rule with the condition it missed on.
    NoRule(Vec<(String, String)>),
    /// The first rule with no false condition names a fact that is not known.
    Unknown {
        rule: String,
        fact: String,
        why: String,
    },
    /// The path that came nearest, its first missing stage, and each receipt left.
    Stage {
        rule: String,
        path: String,
        stage: String,
        refused: Vec<Refusal>,
    },
}

/// The decision: the revision it was judged under and the outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Judgement {
    pub revision: Option<u64>,
    pub outcome: Outcome,
}

impl Judgement {
    pub fn holds(&self) -> bool {
        matches!(self.outcome, Outcome::Holds { .. })
    }
}

impl fmt::Display for Judgement {
    /// The `land check` item 2 text after `receipt: `.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let rev = self.revision.unwrap_or(0);
        match &self.outcome {
            Outcome::Unreadable(why) => {
                write!(
                    f,
                    "missing: review policy not readable ({})",
                    single_line(why, 256)
                )
            }
            Outcome::Holds { rule, path, stages } => {
                write!(f, "holds (policy r{rev}, rule {rule}, path {path}: ")?;
                for (i, t) in stages.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(
                        f,
                        "{} = {} seq {} ({}, {}",
                        t.stage,
                        single_line(&t.seat, SHOWN),
                        t.seq,
                        single_line(&t.model, SHOWN),
                        t.proof.as_str()
                    )?;
                    if t.carry != Carry::Exact {
                        write!(f, ", {}", t.carry.as_str())?;
                    }
                    f.write_str(")")?;
                }
                f.write_str(")")
            }
            Outcome::Unknown { rule, fact, why } => write!(
                f,
                "missing: {fact} not known ({}) (policy r{rev}, rule {rule})",
                single_line(why, 256)
            ),
            Outcome::NoRule(misses) => {
                write!(f, "missing (policy r{rev}: no rule matches")?;
                for (rule, why) in misses {
                    write!(f, "; {rule}: {why}")?;
                }
                f.write_str(")")
            }
            Outcome::Stage {
                rule,
                path,
                stage,
                refused,
            } => {
                write!(
                    f,
                    "missing (policy r{rev}, rule {rule}, path {path}: {stage} missing"
                )?;
                if refused.is_empty() {
                    f.write_str("; no receipt left")?;
                }
                for r in refused {
                    write!(
                        f,
                        "; {} seq {}: {}",
                        single_line(&r.seat, SHOWN),
                        r.seq,
                        r.why
                    )?;
                }
                f.write_str(")")
            }
        }
    }
}

/// Judge `receipts` for `change` under `policy`, the document in force (`Err`: none, with
/// the reason; see [`crate::review_policy::served`]).
pub fn judge(policy: Result<&PolicyDoc, &str>, change: &Change, receipts: &[Receipt]) -> Judgement {
    let doc = match policy {
        Ok(d) => d,
        Err(why) => {
            return Judgement {
                revision: None,
                outcome: Outcome::Unreadable(why.to_string()),
            };
        }
    };
    let revision = Some(doc.revision);
    let parsed = match doc.policy() {
        Ok(p) => p,
        Err(why) => {
            return Judgement {
                revision,
                outcome: Outcome::Unreadable(why),
            };
        }
    };
    let change = Normal::of(change, receipts);
    let mut misses = Vec::new();
    for rule in &parsed.rule {
        let outcome = match when(&rule.when, &change) {
            When3::False(why) => {
                misses.push((rule.id.clone(), why));
                continue;
            }
            When3::Unknown { fact, why } => Outcome::Unknown {
                rule: rule.id.clone(),
                fact,
                why,
            },
            When3::True => judge_rule(&parsed, rule, &change, receipts),
        };
        return Judgement { revision, outcome };
    }
    Judgement {
        revision,
        outcome: Outcome::NoRule(misses),
    }
}

/// The change's facts as the conditions read them: an empty author or contributor list
/// is unknown, and receipts with findings move the newest finding.
struct Normal<'a> {
    repo: Fact<&'a str>,
    authors: Fact<&'a [String]>,
    contributors: Fact<&'a [String]>,
    signers: Fact<&'a [String]>,
    class: &'a Fact<String>,
    risk: &'a Fact<String>,
    last_finding: Fact<Option<u64>>,
}

impl<'a> Normal<'a> {
    fn of(c: &'a Change, receipts: &[Receipt]) -> Self {
        let list = |f: &'a Fact<Vec<String>>, what: &str| match f {
            Fact::Known(v) if v.is_empty() => Fact::Unknown(format!("no {what} recorded")),
            Fact::Known(v) => Fact::Known(v.as_slice()),
            Fact::Unknown(w) => Fact::Unknown(w.clone()),
        };
        let found = receipts
            .iter()
            .filter(|r| r.verdict != "clean")
            .map(|r| r.seq)
            .max();
        Normal {
            repo: match &c.repo {
                Fact::Known(r) => Fact::Known(r.as_str()),
                Fact::Unknown(w) => Fact::Unknown(w.clone()),
            },
            authors: list(&c.authors, "authors"),
            contributors: list(&c.contributors, "contributors"),
            signers: match &c.signers {
                Fact::Known(v) => Fact::Known(v.as_slice()),
                Fact::Unknown(w) => Fact::Unknown(w.clone()),
            },
            class: &c.class,
            risk: &c.risk,
            last_finding: match &c.last_finding {
                Fact::Known(f) => Fact::Known((*f).max(found)),
                Fact::Unknown(w) => Fact::Unknown(w.clone()),
            },
        }
    }
}

fn alternatives(globs: &[String]) -> String {
    globs.join("|")
}

fn any_glob(globs: &[String], text: &str) -> bool {
    globs.iter().any(|g| glob(g, text))
}

fn unknown(what: &str, why: &str) -> String {
    format!("{what} not known ({})", single_line(why, 256))
}

/// A `when` against the change's facts.
enum When3 {
    True,
    /// A condition is false, with why.
    False(String),
    /// None is false; the first that names an unknown fact, with its reason.
    Unknown {
        fact: String,
        why: String,
    },
}

/// Whether `w` matches: false when one condition is false; else unknown when one names
/// an unknown fact; else true.
fn when(w: &When, c: &Normal<'_>) -> When3 {
    let mut first_unknown = None;
    for (key, globs) in w.keys() {
        let (fact, value) = match key {
            "repo" => (
                "repo",
                c.repo.known().map(|r| {
                    (!any_glob(globs, r)).then(|| {
                        format!(
                            "repo {} is not one of {}",
                            single_line(r, SHOWN),
                            alternatives(globs)
                        )
                    })
                }),
            ),
            "authors_within" | "authors_include" => (
                "authors",
                c.authors.known().map(|a| {
                    let within = key == "authors_within";
                    let listed = |f: &String| any_glob(globs, f);
                    let ok = if within {
                        a.iter().all(listed)
                    } else {
                        a.iter().any(listed)
                    };
                    (!ok).then(|| {
                        format!(
                            "authors {} {} {}",
                            single_line(&a.join(", "), SHOWN),
                            if within {
                                "are not within"
                            } else {
                                "include none of"
                            },
                            alternatives(globs)
                        )
                    })
                }),
            ),
            _ => {
                let (fact, f) = if key == "class" {
                    ("class", c.class)
                } else {
                    ("risk", c.risk)
                };
                let value = match f {
                    Fact::Known(v) => Ok((!any_glob(globs, v)).then(|| {
                        format!(
                            "{key} {} is not one of {}",
                            single_line(v, SHOWN),
                            alternatives(globs)
                        )
                    })),
                    // The document's one way to take an unknown class or risk.
                    Fact::Unknown(_) if globs.iter().any(|g| g == "unknown") => Ok(None),
                    Fact::Unknown(why) => Err(why.as_str()),
                };
                (fact, value)
            }
        };
        match value {
            Ok(None) => {}
            Ok(Some(why)) => return When3::False(why),
            Err(why) => {
                first_unknown.get_or_insert_with(|| (fact.to_string(), why.to_string()));
            }
        }
    }
    match first_unknown {
        Some((fact, why)) => When3::Unknown { fact, why },
        None => When3::True,
    }
}

/// How far one path's search got: the stages taken and the first stage it missed.
struct Attempt {
    taken: Vec<usize>,
    refused: Vec<Refusal>,
}

fn judge_rule(policy: &Policy, rule: &Rule, c: &Normal<'_>, receipts: &[Receipt]) -> Outcome {
    // Paths in order of preference; when none holds, report the one that got furthest
    // (the earlier on a tie).
    let mut nearest: Option<(&Path, Attempt)> = None;
    for path in &rule.path {
        let mut search = Search {
            policy,
            path,
            change: c,
            receipts,
            budget: SEARCH_LIMIT,
            best: None,
        };
        let mut taken = Vec::new();
        if search.assign(&mut taken) {
            return Outcome::Holds {
                rule: rule.id.clone(),
                path: path.id.clone(),
                stages: path
                    .stage
                    .iter()
                    .zip(&taken)
                    .map(|(s, &i)| {
                        let r = &receipts[i];
                        Taken {
                            stage: s.id.clone(),
                            seq: r.seq,
                            seat: r.seat.clone(),
                            family: r.family.clone(),
                            model: r.model.clone(),
                            proof: match r.proof {
                                ProofFact::Proven { kind, .. } => kind,
                                ProofFact::Refused(_) => {
                                    unreachable!("a refused proof takes no stage")
                                }
                            },
                            carry: r.carry,
                        }
                    })
                    .collect(),
            };
        }
        let attempt = search.best.unwrap_or(Attempt {
            taken: Vec::new(),
            refused: Vec::new(),
        });
        if nearest
            .as_ref()
            .is_none_or(|(_, a)| attempt.taken.len() > a.taken.len())
        {
            nearest = Some((path, attempt));
        }
    }
    let (path, attempt) = nearest.expect("a validated rule has a path");
    Outcome::Stage {
        rule: rule.id.clone(),
        path: path.id.clone(),
        stage: path.stage[attempt.taken.len()].id.clone(),
        refused: attempt.refused,
    }
}

struct Search<'a> {
    policy: &'a Policy,
    path: &'a Path,
    change: &'a Normal<'a>,
    receipts: &'a [Receipt],
    budget: usize,
    best: Option<Attempt>,
}

impl Search<'_> {
    /// Fill the stages from `taken.len()` on, each with the latest receipt that fits
    /// and leaves the later stages satisfiable. A receipt takes one stage.
    fn assign(&mut self, taken: &mut Vec<usize>) -> bool {
        let Some(stage) = self.path.stage.get(taken.len()) else {
            return true;
        };
        let mut fits = Vec::new();
        let mut refused = Vec::new();
        for (i, r) in self.receipts.iter().enumerate() {
            if taken.contains(&i) {
                continue;
            }
            match self.refuses(stage, r, taken) {
                None => fits.push(i),
                Some(why) => refused.push(Refusal {
                    seq: r.seq,
                    seat: r.seat.clone(),
                    why,
                }),
            }
        }
        // Latest first; the receipts' order breaks a tie.
        fits.sort_by(|&a, &b| {
            self.receipts[b]
                .seq
                .cmp(&self.receipts[a].seq)
                .then(a.cmp(&b))
        });
        if fits.is_empty()
            && self
                .best
                .as_ref()
                .is_none_or(|b| taken.len() > b.taken.len())
        {
            self.best = Some(Attempt {
                taken: taken.clone(),
                refused,
            });
        }
        for i in fits {
            if self.budget == 0 {
                return false;
            }
            self.budget -= 1;
            taken.push(i);
            if self.assign(taken) {
                return true;
            }
            taken.pop();
        }
        false
    }

    /// The first fact on which `r` fails `stage`, with `taken` the earlier stages.
    fn refuses(&self, stage: &Stage, r: &Receipt, taken: &[usize]) -> Option<String> {
        if r.verdict != "clean" {
            return Some(format!(
                "verdict {}, needs clean",
                single_line(&r.verdict, SHOWN)
            ));
        }
        let needs = stage
            .proof
            .iter()
            .map(|p| p.as_str())
            .collect::<Vec<_>>()
            .join("|");
        match &r.proof {
            ProofFact::Refused(why) => {
                return Some(format!(
                    "proof refused ({}), needs {needs}",
                    single_line(why, 256)
                ));
            }
            ProofFact::Proven { kind, note } if !stage.proof.contains(kind) => {
                let note = note
                    .as_deref()
                    .map(|n| format!(" ({})", single_line(n, 256)))
                    .unwrap_or_default();
                return Some(format!("proof {}{note}, needs {needs}", kind.as_str()));
            }
            ProofFact::Proven { .. } => {}
        }
        if let Some(who) = self.policy.reviewer(stage) {
            for (key, globs) in who.keys() {
                let value = match key {
                    "seat" => Ok(r.seat.as_str()),
                    "family" => Ok(r.family.as_str()),
                    "model" => Ok(r.model.as_str()),
                    "effort" => r.effort.known().map(String::as_str),
                    _ => r.runtime.known().map(String::as_str),
                };
                match value {
                    Ok(v) if any_glob(globs, v) => {}
                    Ok(v) => {
                        return Some(format!(
                            "{key} {} is not one of {}",
                            single_line(v, SHOWN),
                            alternatives(globs)
                        ));
                    }
                    Err(why) => {
                        return Some(format!(
                            "{}, needs {}",
                            unknown(key, why),
                            alternatives(globs)
                        ));
                    }
                }
            }
        }
        match (&stage.main, &r.main) {
            (MainNeed::Any, _)
            | (MainNeed::Disjoint, MainFact::Current | MainFact::Disjoint)
            | (MainNeed::Current, MainFact::Current) => {}
            (need, MainFact::Disjoint) => {
                return Some(format!(
                    "main: reviewed an earlier main, needs {}",
                    need.as_str()
                ));
            }
            (need, MainFact::NotCarried(why)) => {
                return Some(format!(
                    "main: not carried ({}), needs {}",
                    single_line(why, 256),
                    need.as_str()
                ));
            }
        }
        if r.carry != Carry::Exact && !stage.carry.contains(&r.carry) {
            let needs = std::iter::once("exact")
                .chain(stage.carry.iter().map(|c| c.as_str()))
                .collect::<Vec<_>>()
                .join("|");
            return Some(format!("carry {}, needs {needs}", r.carry.as_str()));
        }
        let earlier = |id: &str| {
            self.path
                .stage
                .iter()
                .position(|s| s.id == id)
                .and_then(|n| taken.get(n))
                .map(|&i| &self.receipts[i])
        };
        for e in &stage.family_not_in {
            let family = r.family.as_str();
            let hit = match e {
                Exclusion::Authors | Exclusion::Contributors => self
                    .change
                    .authors
                    .known()
                    .map(|a| a.iter().any(|f| f == family)),
                Exclusion::Signers => self
                    .change
                    .signers
                    .known()
                    .map(|a| a.iter().any(|f| f == family)),
                Exclusion::Stage(id) => Ok(earlier(id).is_some_and(|o| o.family == family)),
            };
            match hit {
                Ok(false) => {}
                Ok(true) => {
                    return Some(format!(
                        "family {} is among {e}",
                        single_line(family, SHOWN)
                    ));
                }
                Err(why) => return Some(unknown(&e.to_string(), why)),
            }
        }
        for e in &stage.seat_not_in {
            let seat = r.seat.as_str();
            let hit = match e {
                Exclusion::Contributors => self
                    .change
                    .contributors
                    .known()
                    .map(|a| a.iter().any(|s| s == seat)),
                Exclusion::Stage(id) => Ok(earlier(id).is_some_and(|o| o.seat == seat)),
                // Validation refuses these; never let one pass.
                Exclusion::Authors | Exclusion::Signers => Err("names no seats"),
            };
            match hit {
                Ok(false) => {}
                Ok(true) => return Some(format!("seat {} is among {e}", single_line(seat, SHOWN))),
                Err(why) => return Some(unknown(&e.to_string(), why)),
            }
        }
        for id in &stage.after {
            match earlier(id) {
                Some(o) if r.seq > o.seq => {}
                Some(o) => {
                    return Some(format!("seq {} is not after {id} (seq {})", r.seq, o.seq));
                }
                None => return Some(format!("stage {id} has no receipt")),
            }
        }
        if stage.after_findings {
            match &self.change.last_finding {
                Fact::Known(Some(f)) if r.seq <= *f => {
                    return Some(format!("seq {} is not after finding seq {f}", r.seq));
                }
                Fact::Known(_) => {}
                Fact::Unknown(why) => return Some(unknown("findings", why)),
            }
        }
        None
    }
}

#[cfg(test)]
mod tests;
