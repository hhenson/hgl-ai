//! The judgement and the causes of a refusal as text, for people.

use std::fmt;

use super::need::{Accepts, Cause};
use super::{Judgement, Limits, Outcome};
use crate::redact::single_line;
use crate::review_facts::{Carry, Fact, MainFact, ProofFact};

impl Limits {
    pub(super) fn value(&self, text: &str) -> String {
        single_line(text, self.value_bytes)
    }

    pub(super) fn reason(&self, text: &str) -> String {
        single_line(text, self.reason_bytes)
    }

    pub(crate) fn policy_id(&self, id: &str) -> String {
        single_line(id, self.policy_id_bytes)
    }

    pub(crate) fn policy_error(&self, error: &str) -> String {
        single_line(error, self.policy_error_bytes)
    }
}

pub(super) fn alternatives(globs: &[String], limits: &Limits) -> String {
    limits.value(&globs.join("|"))
}

fn unknown(what: &str, why: &str, limits: &Limits) -> String {
    format!("{what} not known ({})", limits.reason(why))
}

/// What the review line says of a review at `head`, an earlier one.
pub(crate) fn mended(head: &str) -> String {
    let head = head.get(..12).unwrap_or(head);
    format!("reviewed at {head}, small points mended since")
}

impl Cause {
    /// The cause as text, for a receipt that `accepts` refuses.
    pub(super) fn shown(&self, accepts: &Accepts, limits: &Limits) -> String {
        match self {
            Self::Verdict(verdict) => format!("verdict {}, needs clean", limits.value(verdict)),
            Self::Early => "not asked for after the designer's read".into(),
            Self::Writer(family) => format!(
                "reviewer family {} is among writer families [{}]",
                limits.value(family),
                limits.value(
                    &accepts
                        .wrote
                        .known()
                        .map_or(String::new(), |w| w.join(", "))
                )
            ),
            Self::Proof(proof) => {
                let needs = accepts.proof.iter().map(|p| p.as_str());
                let needs = needs.collect::<Vec<_>>().join("|");
                match proof {
                    ProofFact::Refused(why) => {
                        format!("proof refused ({}), needs {needs}", limits.reason(why))
                    }
                    ProofFact::Proven { kind, note } => {
                        let note = note.as_deref();
                        let note = note.map(|n| format!(" ({})", limits.reason(n)));
                        let note = note.unwrap_or_default();
                        format!("proof {}{note}, needs {needs}", kind.as_str())
                    }
                }
            }
            Self::Who { key, value } => {
                let globs = accepts.who.get(key).map_or(&[][..], Vec::as_slice);
                let globs = alternatives(globs, limits);
                let key = key.as_str();
                match value {
                    Fact::Known(v) => format!("{key} {} is not one of {globs}", limits.value(v)),
                    Fact::Unknown(why) => format!("{}, needs {globs}", unknown(key, why, limits)),
                }
            }
            Self::Main(main) => {
                let need = accepts.main.as_str();
                match main {
                    MainFact::Current => "main: needs an exact receipt on published main".into(),
                    MainFact::Disjoint | MainFact::Published { not_disjoint: None } => {
                        format!("main: reviewed an earlier main, needs {need}")
                    }
                    MainFact::NotCarried(why)
                    | MainFact::Published {
                        not_disjoint: Some(why),
                    } => format!("main: not carried ({}), needs {need}", limits.reason(why)),
                }
            }
            Self::Carry(carry) => {
                let needs =
                    std::iter::once("exact").chain(accepts.carry.iter().map(|c| c.as_str()));
                let needs = needs.collect::<Vec<_>>().join("|");
                format!("carry {}, needs {needs}", carry.as_str())
            }
            Self::Family { family, by } => {
                format!("family {} is among {by}", limits.value(family))
            }
            Self::Seat { seat, by } => format!("seat {} is among {by}", limits.value(seat)),
            Self::Unknown { fact, why } => unknown(fact, why, limits),
            Self::Order { seq, after } => match after.seq {
                Some(than) => format!("seq {seq} is not after {} (seq {than})", after.stage),
                None => format!("stage {} has no receipt", after.stage),
            },
            Self::Finding { seq, finding } => {
                format!("seq {seq} is not after finding seq {finding}")
            }
        }
    }
}

impl fmt::Display for Judgement {
    /// [`Judgement::shown`] with the default limits.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.shown(&Limits::default()), f)
    }
}

/// A judgement as text, bounded by the limits in force.
pub(crate) struct Shown<'a> {
    pub(super) judgement: &'a Judgement,
    pub(super) limits: &'a Limits,
}

impl fmt::Display for Shown<'_> {
    /// The `land check` item 2 text after `receipt: `.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { judgement, limits } = self;
        let rev = judgement.revision.unwrap_or(0);
        match &judgement.outcome {
            Outcome::Unreadable(why) => {
                if judgement.revision.is_some() {
                    write!(f, "policy r{rev} ")?;
                }
                write!(
                    f,
                    "missing: review policy not readable ({})",
                    limits.reason(why)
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
                        limits.value(&t.seat),
                        t.seq,
                        limits.value(&t.model),
                        t.proof.as_str()
                    )?;
                    if t.carry != Carry::Exact {
                        write!(f, ", {}", t.carry.as_str())?;
                    }
                    if let Some(head) = &t.mended {
                        write!(f, ", {}", mended(head))?;
                    }
                    f.write_str(")")?;
                }
                f.write_str(")")
            }
            Outcome::Skipped => f.write_str("review not required by flow"),
            Outcome::Waived { tier } => write!(
                f,
                "waived: the landing settings ask for no review at tier {tier} (policy r{rev})"
            ),
            Outcome::Unknown { rule, fact, why } => write!(
                f,
                "missing: {fact} not known ({}) (policy r{rev}, rule {rule})",
                limits.reason(why)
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
                    write!(f, "; {} seq {}: {}", limits.value(&r.seat), r.seq, r.why)?;
                }
                f.write_str(")")
            }
        }
    }
}
