//! What a stage accepts, as data, and the one match of a receipt against it
//! (hgl-ai#8197). [`Accepts`] holds all that [`fits`] asks of a receipt, with the facts of
//! the change and of the earlier stages already put in.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::search::{Found, Search};
use super::{Limits, MainFact, NONE, Normal, When3, any_glob, when};
use crate::review_facts::{Carry, Change, Fact, Proof, ProofFact, Receipt};
pub use crate::review_policy::Key;
use crate::review_policy::{Exclusion, Path, Policy, Reviewer, TrainMain};

/// Families or seats that a stage refuses, and what makes them so. While they are not
/// known it refuses every receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Barred {
    pub by: Exclusion,
    /// Empty for an earlier stage that has no receipt yet.
    pub names: Fact<Vec<String>>,
}

/// An earlier stage whose receipt must come first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct After {
    pub stage: String,
    /// The place of its receipt. `None`: it has none yet, so no receipt fits.
    pub seq: Option<u64>,
}

/// What a stage accepts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Accepts {
    /// Globs per key. An absent key accepts anything; an unknown fact matches none.
    pub who: BTreeMap<Key, Vec<String>>,
    pub proof: Vec<Proof>,
    /// Whether a family that wrote the change counts.
    pub writers_count: bool,
    /// The families that wrote it.
    pub wrote: Fact<Vec<String>>,
    pub family_not: Vec<Barred>,
    pub seat_not: Vec<Barred>,
    pub main: TrainMain,
    /// The carry kinds besides `exact`.
    pub carry: Vec<Carry>,
    pub after: Vec<After>,
    /// The finding that the receipt must be later than, if there is one.
    pub after_finding: Fact<Option<u64>>,
    /// Receipts that began before the designer's read ended (#2693). Only the last stage
    /// of a path refuses them.
    pub early: BTreeSet<u64>,
}

/// The first fact on which a receipt fails: the receipt's side of it. The stage's side is
/// in its [`Accepts`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    /// A verdict other than clean.
    Verdict(String),
    /// Not asked for after the designer's read.
    Early,
    /// This family wrote the change.
    Writer(String),
    Proof(ProofFact),
    Who {
        key: Key,
        value: Fact<String>,
    },
    Main(MainFact),
    Carry(Carry),
    Family {
        family: String,
        by: Exclusion,
    },
    Seat {
        seat: String,
        by: Exclusion,
    },
    /// A fact of the change that a condition names is not known.
    Unknown {
        fact: String,
        why: String,
    },
    Order {
        seq: u64,
        after: After,
    },
    Finding {
        seq: u64,
        finding: u64,
    },
}

/// A receipt that does not fit, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refused {
    pub seq: u64,
    pub seat: String,
    pub cause: Cause,
}

/// A review that a path still needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewNeed {
    pub rule: String,
    pub path: String,
    pub stage: String,
    /// The role of the worker that gives it.
    pub role: String,
    /// Whether it is the last stage of its path.
    pub last: bool,
    pub accepts: Accepts,
    /// The receipts left for it. Empty for a stage after the first one missing: none is
    /// matched against it yet.
    pub refused: Vec<Refused>,
}

/// A stage of a path, in the search of it.
pub(super) struct At<'a> {
    pub policy: &'a Policy,
    pub path: &'a Path,
    /// The place of the stage in `path`.
    pub index: usize,
    pub change: &'a Normal<'a>,
    pub receipts: &'a [Receipt],
    /// The receipts of the stages before it. With `None` only the conditions that name no
    /// other stage hold.
    pub taken: Option<&'a [usize]>,
}

impl At<'_> {
    /// [`fits`] for a receipt at this stage, which accepts `accepts`. Each match that a
    /// unit test makes here is compared with the old refusal.
    pub(super) fn fits(&self, accepts: &Accepts, r: &Receipt) -> Result<(), Cause> {
        let said = fits(accepts, r);
        #[cfg(test)]
        tests::same(self, accepts, r, &said, &Limits::default());
        said
    }
}

/// What the stage accepts.
pub(super) fn accepts(at: &At<'_>) -> Accepts {
    let &At {
        policy,
        path,
        index,
        change,
        receipts,
        taken,
    } = at;
    let stage = &path.stage[index];
    let owned = |f: &Fact<&[String]>| match f {
        Fact::Known(v) => Fact::Known(v.to_vec()),
        Fact::Unknown(why) => Fact::Unknown(why.clone()),
    };
    let earlier = |id: &str| {
        let n = path.stage.iter().position(|s| s.id == id)?;
        taken?.get(n).map(|&i| &receipts[i])
    };
    let barred = |by: &Exclusion, names| Barred {
        by: by.clone(),
        names,
    };
    let of_stage = |id: &str, name: fn(&Receipt) -> &String| {
        Fact::Known(earlier(id).map(name).into_iter().cloned().collect())
    };
    let who = policy.reviewer(stage).into_iter().flat_map(Reviewer::keys);
    Accepts {
        who: who.map(|(key, globs)| (key, globs.to_vec())).collect(),
        proof: stage.proof.clone(),
        writers_count: stage.writer_family_counts,
        wrote: owned(&change.authors),
        family_not: stage
            .family_not_in
            .iter()
            .map(|e| match e {
                Exclusion::Authors => barred(e, owned(&change.authors)),
                Exclusion::Signers => barred(e, owned(&change.signers)),
                // The contributors' families are the authors': both facts must be known.
                Exclusion::Contributors => match (&change.contributors, &change.authors) {
                    (Fact::Unknown(why), _) => barred(e, Fact::Unknown(why.clone())),
                    (_, Fact::Unknown(why)) => {
                        barred(&Exclusion::Authors, Fact::Unknown(why.clone()))
                    }
                    (_, authors) => barred(e, owned(authors)),
                },
                Exclusion::Stage(id) => barred(e, of_stage(id, |r| &r.family)),
            })
            .collect(),
        seat_not: stage
            .seat_not_in
            .iter()
            .map(|e| match e {
                Exclusion::Contributors => barred(e, owned(&change.contributors)),
                Exclusion::Stage(id) => barred(e, of_stage(id, |r| &r.seat)),
                // Validation refuses these; never let one pass.
                Exclusion::Authors | Exclusion::Signers => {
                    barred(e, Fact::Unknown("names no seats".into()))
                }
            })
            .collect(),
        main: policy.main_for(stage),
        carry: stage.carry.clone(),
        after: stage
            .after
            .iter()
            .filter(|_| taken.is_some())
            .map(|id| After {
                stage: id.clone(),
                seq: earlier(id).map(|r| r.seq),
            })
            .collect(),
        after_finding: if stage.after_findings {
            change.last_finding.clone()
        } else {
            Fact::Known(None)
        },
        early: if index + 1 == path.stage.len() {
            change.early.clone()
        } else {
            NONE.clone()
        },
    }
}

fn selected(key: Key, r: &Receipt) -> Result<&str, &str> {
    match key {
        Key::Seat => Ok(&r.seat),
        Key::Family => Ok(&r.family),
        Key::Model => Ok(&r.model),
        Key::Effort => r.effort.known().map(String::as_str),
        Key::Runtime => r.runtime.known().map(String::as_str),
    }
}

/// Whether the stage takes `r`; if not, the first fact on which it fails.
pub fn fits(accepts: &Accepts, r: &Receipt) -> Result<(), Cause> {
    let unknown = |fact: &str, why: &str| Cause::Unknown {
        fact: fact.into(),
        why: why.into(),
    };
    if r.verdict != "clean" {
        return Err(Cause::Verdict(r.verdict.clone()));
    }
    if accepts.early.contains(&r.seq) {
        return Err(Cause::Early);
    }
    // First, so that a missing review shows that it needs another family.
    if !accepts.writers_count
        && r.authenticated()
        && accepts.wrote.known().is_ok_and(|w| w.contains(&r.family))
    {
        return Err(Cause::Writer(r.family.clone()));
    }
    match &r.proof {
        ProofFact::Proven { kind, .. } if accepts.proof.contains(kind) => {}
        proof => return Err(Cause::Proof(proof.clone())),
    }
    for (&key, globs) in &accepts.who {
        let value = match selected(key, r) {
            Ok(v) if any_glob(globs, v) => continue,
            Ok(v) => Fact::Known(v.to_owned()),
            Err(why) => Fact::Unknown(why.to_owned()),
        };
        return Err(Cause::Who { key, value });
    }
    let main = match accepts.main {
        TrainMain::Any => true,
        TrainMain::Current => r.main == MainFact::Current,
        TrainMain::Disjoint => r.main.carries(),
        TrainMain::Stacked => {
            matches!(r.main, MainFact::Published { .. }) && r.carry == Carry::Exact
        }
    };
    if !main {
        return Err(Cause::Main(r.main.clone()));
    }
    if r.carry != Carry::Exact && !accepts.carry.contains(&r.carry) {
        return Err(Cause::Carry(r.carry));
    }
    for Barred { by, names } in &accepts.family_not {
        match names.known() {
            Ok(names) if !names.contains(&r.family) => {}
            Ok(_) => {
                return Err(Cause::Family {
                    family: r.family.clone(),
                    by: by.clone(),
                });
            }
            Err(why) => return Err(unknown(&by.to_string(), why)),
        }
    }
    if !accepts.writers_count
        && let Err(why) = accepts.wrote.known()
    {
        return Err(unknown("authors", why));
    }
    for Barred { by, names } in &accepts.seat_not {
        match names.known() {
            Ok(names) if !names.contains(&r.seat) => {}
            Ok(_) => {
                return Err(Cause::Seat {
                    seat: r.seat.clone(),
                    by: by.clone(),
                });
            }
            Err(why) => return Err(unknown(&by.to_string(), why)),
        }
    }
    for after in &accepts.after {
        if after.seq.is_none_or(|seq| r.seq <= seq) {
            return Err(Cause::Order {
                seq: r.seq,
                after: after.clone(),
            });
        }
    }
    match accepts.after_finding.known() {
        Ok(&Some(finding)) if r.seq <= finding => Err(Cause::Finding {
            seq: r.seq,
            finding,
        }),
        Ok(_) => Ok(()),
        Err(why) => Err(unknown("findings", why)),
    }
}

/// The reviews that the matching rule still needs: for each of its paths, in order of
/// preference, the first stage missing and those after it. One path with nothing in it: the
/// review holds. No path: nothing is to be asked for, since no rule is known to match, the
/// rows are not valid, or a search reached its limit and the miss is not proven.
///
/// `early` is as for [`super::judge_early`].
pub fn needs(
    policy: &Policy,
    change: &Change,
    receipts: &[Receipt],
    limits: &Limits,
    early: &BTreeSet<u64>,
) -> Vec<Vec<ReviewNeed>> {
    if policy.validate(limits).is_err() {
        return Vec::new();
    }
    let receipts = &*super::counted(policy, change, receipts);
    let change = Normal {
        early,
        ..Normal::of(change, receipts)
    };
    let mut rules = policy.rule.iter();
    let Some(rule) = rules.find_map(|rule| match when(&rule.when, &change, limits) {
        When3::False(_) => None,
        When3::Unknown { .. } => Some(None),
        When3::True => Some(Some(rule)),
    }) else {
        return Vec::new();
    };
    let Some(rule) = rule else {
        return Vec::new();
    };
    let mut open = Vec::new();
    let mut cut = false;
    for path in &rule.path {
        let missed = match Search::new(policy, path, &change, receipts, limits.search).run() {
            Found::Holds(_) => return vec![Vec::new()],
            Found::Limit => {
                cut = true;
                continue;
            }
            Found::Miss(missed) => missed,
        };
        let first = missed.taken.len();
        let mut refused = missed.refused;
        let stages = path.stage.iter().enumerate().skip(first);
        open.push(
            stages
                .map(|(i, stage)| ReviewNeed {
                    rule: rule.id.clone(),
                    path: path.id.clone(),
                    stage: stage.id.clone(),
                    role: stage.role(i),
                    last: i + 1 == path.stage.len(),
                    accepts: accepts(&At {
                        policy,
                        path,
                        index: i,
                        change: &change,
                        receipts,
                        taken: Some(&missed.taken),
                    }),
                    refused: std::mem::take(&mut refused),
                })
                .collect(),
        );
    }
    if cut { Vec::new() } else { open }
}

/// One rule that a forecast leaves open, with its paths in policy preference order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenRule {
    pub rule: String,
    pub certain: bool,
    pub paths: Vec<Vec<ReviewNeed>>,
}

/// What a forecast leaves open: in policy order, each rule that unknown authors, labels or
/// risk leaves open and then the first that matches, or none when none can apply. `labels`
/// is `None` when issue labels are unknown. A forecast has no receipts and no place in a
/// train, so `refused` is empty and `main` is the stage's own `main`.
pub fn forecast(
    policy: &Policy,
    change: &Change,
    labels: Option<&[String]>,
    limits: &Limits,
) -> Result<Vec<OpenRule>, String> {
    policy.validate(limits)?;
    let change = Normal {
        labels,
        ..Normal::of(change, &[])
    };
    let mut open = Vec::new();
    for rule in &policy.rule {
        let certain = match when(&rule.when, &change, limits) {
            When3::False(_) => continue,
            When3::Unknown { .. } => false,
            When3::True => true,
        };
        let paths = rule
            .path
            .iter()
            .map(|path| {
                path.stage
                    .iter()
                    .enumerate()
                    .map(|(i, stage)| {
                        let mut need = accepts(&At {
                            policy,
                            path,
                            index: i,
                            change: &change,
                            receipts: &[],
                            taken: Some(&[]),
                        });
                        need.main = stage.main.into();
                        ReviewNeed {
                            rule: rule.id.clone(),
                            path: path.id.clone(),
                            stage: stage.id.clone(),
                            role: stage.role(i),
                            last: i + 1 == path.stage.len(),
                            accepts: need,
                            refused: Vec::new(),
                        }
                    })
                    .collect()
            })
            .collect();
        open.push(OpenRule {
            rule: rule.id.clone(),
            certain,
            paths,
        });
        if certain {
            break;
        }
    }
    Ok(open)
}

#[cfg(test)]
mod tests;
