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
                if self.revision.is_some() {
                    write!(f, "policy r{rev} ")?;
                }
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
            Outcome::SearchLimit { rule, path, limit } => write!(
                f,
                "missing (policy r{rev}, rule {rule}, path {path}: search limit of \
                 {limit} assignments reached before every choice was tried)"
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
/// the reason; see [`crate::review_policy::PolicyDoc::retained`]).
pub fn judge(policy: Result<&PolicyDoc, &str>, change: &Change, receipts: &[Receipt]) -> Judgement {
    judge_with(policy, change, receipts, SEARCH_LIMIT)
}

/// [`judge`] with `limit` assignments per path.
pub(crate) fn judge_with(
    policy: Result<&PolicyDoc, &str>,
    change: &Change,
    receipts: &[Receipt],
    limit: usize,
) -> Judgement {
    let doc = match policy {
        Ok(d) => d,
        Err(why) => {
            return Judgement {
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
                revision,
                outcome: Outcome::Unreadable(why.to_owned()),
            };
        }
    };
    if doc.revision() == 0 || parsed.validate().is_err() {
        return Judgement {
            revision,
            outcome: Outcome::Unreadable("invalid rules revision or review rows".into()),
        };
    }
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
            When3::True => judge_rule(parsed, rule, &change, receipts, limit),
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
    single_line(&globs.join("|"), SHOWN)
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
                        !a.is_empty() && a.iter().all(listed)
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

/// One path's search: the stages it filled, the nearest miss, or the limit reached.
enum Found {
    Holds(Vec<usize>),
    Miss(Attempt),
    Limit,
}

fn judge_rule(
    policy: &Policy,
    rule: &Rule,
    c: &Normal<'_>,
    receipts: &[Receipt],
    limit: usize,
) -> Outcome {
    // Paths in order of preference; when none holds, report the one that got furthest
    // (the earlier on a tie), unless a search was cut short: then the miss is not proven.
    let mut nearest: Option<(&Path, Attempt)> = None;
    let mut cut: Option<&Path> = None;
    for path in &rule.path {
        let mut search = Search::new(policy, path, c, receipts, limit);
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
            limit,
        };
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
    /// Per stage, the receipts that meet its conditions on no earlier stage: a superset
    /// of those that can take it, so a stage left with none of them cannot be filled.
    candidates: Vec<Vec<usize>>,
    /// How many stages, from the first, the search fills.
    end: usize,
    budget: usize,
    cut: bool,
}

impl<'a> Search<'a> {
    fn new(
        policy: &'a Policy,
        path: &'a Path,
        change: &'a Normal<'a>,
        receipts: &'a [Receipt],
        limit: usize,
    ) -> Self {
        let mut s = Search {
            policy,
            path,
            change,
            receipts,
            candidates: Vec::new(),
            end: path.stage.len(),
            budget: limit,
            cut: false,
        };
        s.candidates = path
            .stage
            .iter()
            .map(|st| {
                (0..receipts.len())
                    .filter(|&i| s.refuses(st, &receipts[i], None).is_none())
                    .collect()
            })
            .collect();
        s
    }

    fn run(&mut self) -> Found {
        let mut taken = Vec::new();
        if self.assign(&mut taken) {
            return Found::Holds(taken);
        }
        // No assignment fills the path. The missing stage is the one after the longest
        // prefix some assignment fills (an earlier stage that took a receipt a later
        // one needed is not the miss); that prefix leaves the stage no receipt.
        for end in (0..self.path.stage.len()).rev() {
            if self.cut {
                return Found::Limit;
            }
            self.end = end;
            let mut taken = Vec::new();
            if self.assign(&mut taken) {
                let (_, refused) = self.fits(&taken);
                return Found::Miss(Attempt { taken, refused });
            }
        }
        Found::Limit
    }

    /// Whether `seq` is already taken: copies of one original take one stage.
    fn used(&self, taken: &[usize], seq: u64) -> bool {
        taken.iter().any(|&t| self.receipts[t].seq == seq)
    }

    /// The receipts that can take the next stage, latest first, and the others with
    /// the fact each failed on.
    fn fits(&self, taken: &[usize]) -> (Vec<usize>, Vec<Refusal>) {
        let stage = &self.path.stage[taken.len()];
        let mut fits = Vec::new();
        let mut refused = Vec::new();
        for (i, r) in self.receipts.iter().enumerate() {
            if self.used(taken, r.seq)
                || fits.iter().any(|&f: &usize| self.receipts[f].seq == r.seq)
            {
                continue;
            }
            match self.refuses(stage, r, Some(taken)) {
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
        (fits, refused)
    }

    /// Whether the stages after `taken` can still each take a distinct unused original
    /// among their candidates (a bipartite matching; a necessary condition).
    fn feasible(&self, taken: &[usize]) -> bool {
        let stages: Vec<Vec<u64>> = self.candidates[taken.len()..self.end]
            .iter()
            .map(|c| {
                let mut seqs: Vec<u64> = c
                    .iter()
                    .map(|&i| self.receipts[i].seq)
                    .filter(|&q| !self.used(taken, q))
                    .collect();
                seqs.sort_unstable();
                seqs.dedup();
                seqs
            })
            .collect();
        fn augment(
            s: usize,
            stages: &[Vec<u64>],
            owner: &mut std::collections::BTreeMap<u64, usize>,
            seen: &mut std::collections::BTreeSet<u64>,
        ) -> bool {
            for &q in &stages[s] {
                if !seen.insert(q) {
                    continue;
                }
                let free = match owner.get(&q) {
                    None => true,
                    Some(&o) => augment(o, stages, owner, seen),
                };
                if free {
                    owner.insert(q, s);
                    return true;
                }
            }
            false
        }
        let mut owner = std::collections::BTreeMap::new();
        (0..stages.len()).all(|s| augment(s, &stages, &mut owner, &mut Default::default()))
    }

    /// Fill the stages from `taken.len()` to `end`, each with the latest receipt that
    /// fits and leaves the later stages satisfiable. One original takes one stage.
    fn assign(&mut self, taken: &mut Vec<usize>) -> bool {
        self.assign_when(taken, &|_, _| true)
    }

    fn assign_when(
        &mut self,
        taken: &mut Vec<usize>,
        accepts: &impl Fn(&Self, &[usize]) -> bool,
    ) -> bool {
        if taken.len() == self.end {
            return accepts(self, taken);
        }
        let (fits, _) = self.fits(taken);
        for i in fits {
            if self.budget == 0 {
                self.cut = true;
                return false;
            }
            self.budget -= 1;
            taken.push(i);
            if self.feasible(taken) && self.assign_when(taken, accepts) {
                return true;
            }
            taken.pop();
            if self.cut {
                return false;
            }
        }
        false
    }

    /// The first fact on which `r` fails `stage`, with `taken` the earlier stages. With
    /// `None` only the conditions that do not depend on earlier stages are checked.
    fn refuses(&self, stage: &Stage, r: &Receipt, taken: Option<&[usize]>) -> Option<String> {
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
                .and_then(|n| taken?.get(n))
                .map(|&i| &self.receipts[i])
        };
        for e in &stage.family_not_in {
            let family = r.family.as_str();
            let hit = match e {
                Exclusion::Authors => self
                    .change
                    .authors
                    .known()
                    .map(|a| a.iter().any(|f| f == family)),
                // The contributors' families are the authors': both facts must be known.
                Exclusion::Contributors => match self.change.contributors.known() {
                    Err(why) => Err(why),
                    Ok(_) => match self.change.authors.known() {
                        Ok(a) => Ok(a.iter().any(|f| f == family)),
                        Err(why) => return Some(unknown("authors", why)),
                    },
                },
                Exclusion::Signers => self
                    .change
                    .signers
                    .known()
                    .map(|a| a.iter().any(|f| f == family)),
                Exclusion::Stage(_) if taken.is_none() => Ok(false),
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
                Exclusion::Stage(_) if taken.is_none() => Ok(false),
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
        for id in stage.after.iter().filter(|_| taken.is_some()) {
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

/// Visit the judge's first miss, then the other paths in document order.
/// Use the very same prefix assignment and refusal checks for a prospective
/// receipt. A later stage always gets a different worker, even if the row
/// omitted an explicit seat exclusion.
pub(crate) fn alternatives_for<T>(
    doc: &PolicyDoc,
    change: &Change,
    receipts: &[Receipt],
    judgement: &Judgement,
    mut pick: impl FnMut(&Path, usize, &mut dyn FnMut(&Receipt) -> Option<String>) -> Result<T, String>,
) -> Result<T, String> {
    let Outcome::Stage { rule, path, .. } = &judgement.outcome else {
        return Err(judgement.to_string());
    };
    let policy = doc.rows()?;
    let rule = policy
        .rule
        .iter()
        .find(|r| r.id == *rule)
        .ok_or("missing rule")?;
    let change = Normal::of(change, receipts);
    let mut attempts = Vec::new();
    for p in rule
        .path
        .iter()
        .filter(|p| p.id == *path)
        .chain(rule.path.iter().filter(|p| p.id != *path))
    {
        let mut search = Search::new(policy, p, &change, receipts, SEARCH_LIMIT);
        let Found::Miss(attempt) = search.run() else {
            return Err("unproved missing stage".into());
        };
        let index = attempt.taken.len();
        let stage = &p.stage[index];
        let mut refuses = |r: &Receipt| {
            let reason = |s: &Search<'_>, taken: &[usize]| {
                if taken.iter().any(|&i| receipts[i].seat == r.seat) {
                    return Some("worker already took an earlier stage".into());
                }
                s.refuses(stage, r, Some(taken))
            };
            let why = reason(&search, &attempt.taken)?;
            // A different assignment of the same length can satisfy a seat
            // or family exclusion. All offers share this path's budget.
            if index > 0
                && search.refuses(stage, r, None).is_none()
                && search.assign_when(&mut Vec::new(), &|s, t| reason(s, t).is_none())
            {
                return None;
            }
            Some(why)
        };
        let result = pick(p, index, &mut refuses);
        if search.cut {
            return Err(format!(
                "rule {} path {} stage {}: review search limit reached",
                rule.id, p.id, stage.id
            ));
        }
        match result {
            Ok(selected) => return Ok(selected),
            Err(why) => attempts.push(format!(
                "path {} stage {}: {}",
                p.id,
                stage.id,
                single_line(&why, 256)
            )),
        }
    }
    Err(format!("rule {}: {}", rule.id, attempts.join("; ")))
}

#[cfg(test)]
mod tests;
