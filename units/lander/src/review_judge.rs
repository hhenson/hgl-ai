//! The judge (hgl-ai#2526, comment 90732 section 5): `judge(policy, change, receipts)`,
//! a pure function of the policy in force and the facts ([`crate::review_facts`]). No I/O,
//! no bus or forge type, and no family, model, runtime or rule in code: the document names
//! them all. Code keeps one behaviour of its own: an unknown fact never satisfies a
//! condition that names it, and an unreadable policy is `missing`. In `when`, a rule with
//! a false condition does not match; with none false and one on an unknown fact, judging
//! stops there (comment 90777, point 1) unless the document lists `unknown` for `class` or
//! `risk`.

use std::borrow::Cow;
use std::collections::BTreeSet;

use hgl_ai_kit::Seat;
use serde::{Deserialize, Serialize};

use crate::review_facts::{Carry, Change, Fact, MainFact, Proof, ProofFact, Receipt};
use crate::review_policy::{Path, Policy, PolicyDoc, Rule, When, glob};

pub mod need;
mod search;
pub(crate) mod show;

use need::{At, accepts};
use search::{Found, Search};
use show::{Shown, alternatives};

/// The judge's figures (`figures.review_*` and `figures.policy_*`). The search limit can
/// leave a review unproven; the others only bound the text that is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The most stage assignments one path's search tries before it gives up as missing.
    pub search: usize,
    /// Bytes of a seat, model or other value, or a list of them.
    pub value_bytes: usize,
    /// Bytes of one reason, such as a refused proof or an unknown fact.
    pub reason_bytes: usize,
    /// Bytes of an id quoted from review rows that are refused.
    pub policy_id_bytes: usize,
    /// Bytes of the decoder's error for review rows it cannot read.
    pub policy_error_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            search: 100_000,
            value_bytes: 128,
            reason_bytes: 256,
            policy_id_bytes: 80,
            policy_error_bytes: 512,
        }
    }
}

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
    /// As [`Receipt::mended`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mended: Option<String>,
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
    /// The landing settings ask for no review at this tier. The judge never gives it:
    /// the gate puts it in place of what was judged.
    Waived {
        tier: u8,
    },
    Skipped,
    /// No policy in force.
    Unreadable(String),
    /// No rule's `when` matches; each rule with the condition it missed on.
    NoRule(Vec<(String, String)>),
    /// A path's search reached the assignment limit before every choice was tried: the
    /// miss is not proven, so nothing is to be asked for on its account.
    SearchLimit {
        rule: String,
        path: String,
        limit: usize,
    },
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) judged: Option<serde_json::Value>,
    pub revision: Option<u64>,
    pub outcome: Outcome,
}

impl Judgement {
    pub(crate) fn shown<'a>(&'a self, limits: &'a Limits) -> Shown<'a> {
        Shown {
            judgement: self,
            limits,
        }
    }

    /// This judgement where the landing settings ask for no review at `tier`. It keeps
    /// the revision: a freeze is read from the same document.
    pub(crate) fn waived(self, tier: u8) -> Self {
        Self {
            outcome: Outcome::Waived { tier },
            ..self
        }
    }

    pub fn holds(&self) -> bool {
        matches!(self.outcome, Outcome::Holds { .. })
    }

    /// The earlier head whose review holds here, its small findings mended since.
    pub(crate) fn mended(&self) -> Option<&str> {
        let Outcome::Holds { stages, .. } = &self.outcome else {
            return None;
        };
        stages.iter().find_map(|t| t.mended.as_deref())
    }

    /// Whether the stage that is missing refuses the families that wrote the change.
    pub(crate) fn lacks_another_family(&self, policy: Result<&PolicyDoc, &str>) -> bool {
        let Outcome::Stage {
            rule, path, stage, ..
        } = &self.outcome
        else {
            return false;
        };
        policy.and_then(PolicyDoc::rows).is_ok_and(|p| {
            p.stages(rule)
                .any(|(p, s)| p.id == *path && s.id == *stage && !s.writer_family_counts)
        })
    }

    /// The rule whose stages were judged, if one matched.
    pub(crate) fn rule(&self) -> Option<&str> {
        match &self.outcome {
            Outcome::Holds { rule, .. }
            | Outcome::Stage { rule, .. }
            | Outcome::SearchLimit { rule, .. } => Some(rule),
            _ => None,
        }
    }

    /// Whether a stage of the rule judged takes `r` for `change`, by every condition
    /// that names no other stage. A receipt of a family that wrote the change must also
    /// have the stage's role, as in `units/coordinator/src/proof.rs`.
    pub(crate) fn takes(
        &self,
        policy: Result<&PolicyDoc, &str>,
        change: &Change,
        r: &Receipt,
    ) -> bool {
        self.any_stage(policy, change, r, true)
    }

    /// [`Self::takes`] without the role, which [`judge`] does not ask for: whether `r`
    /// can fill a stage of the rule judged.
    pub(crate) fn can_fill(
        &self,
        policy: Result<&PolicyDoc, &str>,
        change: &Change,
        r: &Receipt,
    ) -> bool {
        self.any_stage(policy, change, r, false)
    }

    fn any_stage(
        &self,
        policy: Result<&PolicyDoc, &str>,
        change: &Change,
        r: &Receipt,
        by_role: bool,
    ) -> bool {
        let (Some(rule), Ok(policy)) = (self.rule(), policy.and_then(PolicyDoc::rows)) else {
            return false;
        };
        let wrote = change.authors.known().is_ok_and(|a| a.contains(&r.family));
        let role = match Seat::from_key(&r.seat) {
            Ok(Seat::Worker { role, .. }) => Some(role),
            _ => None,
        };
        let change = Normal::of(change, &[]);
        let paths = policy.rule.iter().filter(|x| x.id == rule);
        paths.flat_map(|x| &x.path).any(|path| {
            path.stage.iter().enumerate().any(|(i, stage)| {
                let at = At {
                    policy,
                    path,
                    index: i,
                    change: &change,
                    receipts: &[],
                    taken: None,
                };
                (!by_role || !wrote || role.as_ref() == Some(&stage.role(i)))
                    && at.fits(&accepts(&at), r).is_ok()
            })
        })
    }
}

/// Judge `receipts` for `change` under `policy`, the document in force (`Err`: none, with
/// the reason; see [`crate::review_policy::PolicyDoc::retained`]), with the default
/// limits. The service judges with those in force.
pub fn judge(policy: Result<&PolicyDoc, &str>, change: &Change, receipts: &[Receipt]) -> Judgement {
    judge_with(policy, change, receipts, &Limits::default())
}

/// [`judge`] with `limits`.
pub(crate) fn judge_with(
    policy: Result<&PolicyDoc, &str>,
    change: &Change,
    receipts: &[Receipt],
    limits: &Limits,
) -> Judgement {
    judge_early(policy, change, receipts, limits, &NONE)
}

static NONE: BTreeSet<u64> = BTreeSet::new();

/// The receipts that count. Those of an earlier head that the author mended since count as
/// clean where the policy asks for no second review after their findings, and else not at
/// all, as without that setting.
fn counted<'r>(policy: &Policy, change: &Change, receipts: &'r [Receipt]) -> Cow<'r, [Receipt]> {
    if receipts.iter().all(|r| r.mended.is_none()) {
        return Cow::Borrowed(receipts);
    }
    let (mut mended, mut here): (Vec<_>, Vec<_>) =
        receipts.iter().cloned().partition(|r| r.mended.is_some());
    if policy.settles(&change.risk, &mended) {
        for r in &mut mended {
            r.verdict = "clean".into();
        }
        here.extend(mended);
        here.sort_by_key(|r| r.seq);
    }
    Cow::Owned(here)
}

/// [`judge_with`], where the receipts at the EVT places `early` cannot take the last
/// stage of a path: their review began before the designer's read of a contract
/// change ended (#2693). The policy knows nothing of that read.
pub(crate) fn judge_early(
    policy: Result<&PolicyDoc, &str>,
    change: &Change,
    receipts: &[Receipt],
    limits: &Limits,
    early: &BTreeSet<u64>,
) -> Judgement {
    let doc = match policy {
        Ok(d) => d,
        Err(why) => {
            return Judgement {
                judged: None,
                revision: None,
                outcome: Outcome::Unreadable(why.to_string()),
            };
        }
    };
    let revision = Some(doc.revision());
    let parsed = match doc.rows() {
        Ok(p) => p,
        Err(why) => {
            return Judgement {
                judged: None,
                revision,
                outcome: Outcome::Unreadable(why.to_owned()),
            };
        }
    };
    if doc.revision() == 0 || parsed.validate(limits).is_err() {
        return Judgement {
            judged: None,
            revision,
            outcome: Outcome::Unreadable("invalid rules revision or review rows".into()),
        };
    }
    let receipts = &*counted(parsed, change, receipts);
    let change = Normal {
        early,
        ..Normal::of(change, receipts)
    };
    let mut misses = Vec::new();
    for rule in &parsed.rule {
        let outcome = match when(&rule.when, &change, limits) {
            When3::False(why) => {
                misses.push((rule.id.clone(), why));
                continue;
            }
            When3::Unknown { fact, why } => Outcome::Unknown {
                rule: rule.id.clone(),
                fact,
                why,
            },
            When3::True => judge_rule(parsed, rule, &change, receipts, limits),
        };
        return Judgement {
            judged: None,
            revision,
            outcome,
        };
    }
    Judgement {
        judged: None,
        revision,
        outcome: Outcome::NoRule(misses),
    }
}

/// The change's facts as the conditions read them: an empty author or contributor list
/// is unknown, and receipts with findings move the newest finding.
struct Normal<'a> {
    labels: Option<&'a [String]>,
    repo: Fact<&'a str>,
    authors: Fact<&'a [String]>,
    contributors: Fact<&'a [String]>,
    signers: Fact<&'a [String]>,
    class: &'a Fact<String>,
    risk: &'a Fact<String>,
    last_finding: Fact<Option<u64>>,
    /// The receipts that cannot take the last stage.
    early: &'a BTreeSet<u64>,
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
            // A proved pin chain has writers but no model family.
            authors: match (&c.authors, &c.contributors) {
                (Fact::Known(v), Fact::Known(seats))
                    if v.is_empty()
                        && !seats.is_empty()
                        && seats.iter().all(|s| s.starts_with("worker.pin.")) =>
                {
                    Fact::Known(v)
                }
                _ => list(&c.authors, "authors"),
            },
            contributors: list(&c.contributors, "contributors"),
            signers: match &c.signers {
                Fact::Known(v) => Fact::Known(v.as_slice()),
                Fact::Unknown(w) => Fact::Unknown(w.clone()),
            },
            labels: Some(&c.labels),
            class: &c.class,
            risk: &c.risk,
            last_finding: match &c.last_finding {
                Fact::Known(f) => Fact::Known((*f).max(found)),
                Fact::Unknown(w) => Fact::Unknown(w.clone()),
            },
            early: &NONE,
        }
    }
}

fn any_glob(globs: &[String], text: &str) -> bool {
    globs.iter().any(|g| glob(g, text))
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
pub(crate) fn matches_flow(w: &When, change: &Change, limits: &Limits) -> Option<bool> {
    match when(w, &Normal::of(change, &[]), limits) {
        When3::True => Some(true),
        When3::False(_) => Some(false),
        When3::Unknown { .. } => None,
    }
}

fn when(w: &When, c: &Normal<'_>, limits: &Limits) -> When3 {
    let mut first_unknown = None;
    for (key, globs) in w.keys() {
        let (fact, value) = match key {
            "repo" => (
                "repo",
                c.repo.known().map(|r| {
                    (!any_glob(globs, r)).then(|| {
                        format!(
                            "repo {} is not one of {}",
                            limits.value(r),
                            alternatives(globs, limits)
                        )
                    })
                }),
            ),
            "labels" => (
                "labels",
                c.labels.ok_or("issue labels are not known").map(|labels| {
                    (!labels.iter().any(|l| any_glob(globs, l)))
                        .then(|| format!("no issue label matches {}", alternatives(globs, limits)))
                }),
            ),
            "authors_within" | "authors_include" => (
                "authors",
                c.authors.known().map(|a| {
                    let within = key == "authors_within";
                    let listed = |f: &String| any_glob(globs, f);
                    let ok = if within {
                        !a.is_empty() && a.iter().all(listed)
                    } else {
                        a.iter().any(listed)
                    };
                    (!ok).then(|| {
                        format!(
                            "authors {} {} {}",
                            limits.value(&a.join(", ")),
                            if within {
                                "are not within"
                            } else {
                                "include none of"
                            },
                            alternatives(globs, limits)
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
                            limits.value(v),
                            alternatives(globs, limits)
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

fn judge_rule(
    policy: &Policy,
    rule: &Rule,
    c: &Normal<'_>,
    receipts: &[Receipt],
    limits: &Limits,
) -> Outcome {
    // Paths in order of preference; when none holds, report the one that got furthest
    // (the earlier on a tie), unless a search was cut short: then the miss is not proven.
    let mut nearest: Option<(&Path, search::Attempt)> = None;
    let mut cut: Option<&Path> = None;
    for path in &rule.path {
        let mut search = Search::new(policy, path, c, receipts, limits.search);
        match search.run() {
            Found::Holds(taken) => {
                return Outcome::Holds {
                    rule: rule.id.clone(),
                    path: path.id.clone(),
                    stages: path
                        .stage
                        .iter()
                        .zip(&taken)
                        .filter_map(|(s, &i)| {
                            let r = &receipts[i];
                            let ProofFact::Proven { kind, .. } = r.proof else {
                                return None;
                            };
                            Some(Taken {
                                stage: s.id.clone(),
                                seq: r.seq,
                                seat: r.seat.clone(),
                                family: r.family.clone(),
                                model: r.model.clone(),
                                proof: kind,
                                carry: r.carry,
                                mended: r.mended.clone(),
                            })
                        })
                        .collect(),
                };
            }
            Found::Limit => {
                cut.get_or_insert(path);
            }
            Found::Miss(attempt) => {
                if nearest
                    .as_ref()
                    .is_none_or(|(_, a)| attempt.taken.len() > a.taken.len())
                {
                    nearest = Some((path, attempt));
                }
            }
        }
    }
    if let Some(path) = cut {
        return Outcome::SearchLimit {
            rule: rule.id.clone(),
            path: path.id.clone(),
            limit: limits.search,
        };
    }
    let (path, attempt) = nearest.expect("a validated rule has a path");
    let missing = attempt.taken.len();
    let needed = accepts(&At {
        policy,
        path,
        index: missing,
        change: c,
        receipts,
        taken: Some(&attempt.taken),
    });
    let refused = attempt.refused.into_iter().map(|r| Refusal {
        seq: r.seq,
        seat: r.seat,
        why: r.cause.shown(&needed, limits),
    });
    Outcome::Stage {
        rule: rule.id.clone(),
        path: path.id.clone(),
        stage: path.stage[missing].id.clone(),
        refused: refused.collect(),
    }
}

#[cfg(test)]
mod tests;
