//! The refusal as the judge gave it before hgl-ai#8197, word for word: the oracle of the
//! table in [`super`].

use super::*;
use crate::review_judge::show::alternatives;
use crate::review_policy::Stage;

fn unknown(what: &str, why: &str, limits: &Limits) -> String {
    format!("{what} not known ({})", limits.reason(why))
}

pub(super) struct Old<'a> {
    pub policy: &'a Policy,
    pub path: &'a Path,
    pub change: &'a Normal<'a>,
    pub receipts: &'a [Receipt],
    pub limits: &'a Limits,
}

impl Old<'_> {
    pub(super) fn refuses(
        &self,
        stage: &Stage,
        r: &Receipt,
        taken: Option<&[usize]>,
    ) -> Option<String> {
        let limits = self.limits;
        if r.verdict != "clean" {
            return Some(format!("verdict {}, needs clean", limits.value(&r.verdict)));
        }
        let last = self.path.stage.last();
        if last.is_some_and(|s| s.id == stage.id) && self.change.early.contains(&r.seq) {
            return Some("not asked for after the designer's read".into());
        }
        if !stage.writer_family_counts
            && r.authenticated()
            && let Ok(authors) = self.change.authors.known()
            && authors.contains(&r.family)
        {
            return Some(format!(
                "reviewer family {} is among writer families [{}]",
                limits.value(&r.family),
                limits.value(&authors.join(", "))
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
                    limits.reason(why)
                ));
            }
            ProofFact::Proven { kind, note } if !stage.proof.contains(kind) => {
                let note = note
                    .as_deref()
                    .map(|n| format!(" ({})", limits.reason(n)))
                    .unwrap_or_default();
                return Some(format!("proof {}{note}, needs {needs}", kind.as_str()));
            }
            ProofFact::Proven { .. } => {}
        }
        if let Some(who) = self.policy.reviewer(stage) {
            for (key, globs) in who.keys() {
                let key = key.as_str();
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
                            limits.value(v),
                            alternatives(globs, limits)
                        ));
                    }
                    Err(why) => {
                        return Some(format!(
                            "{}, needs {}",
                            unknown(key, why, limits),
                            alternatives(globs, limits)
                        ));
                    }
                }
            }
        }
        match (self.policy.main_for(stage), &r.main) {
            (TrainMain::Any, _) | (TrainMain::Current | TrainMain::Disjoint, MainFact::Current) => {
            }
            (TrainMain::Stacked, MainFact::Current) => {
                return Some("main: needs an exact receipt on published main".into());
            }
            (TrainMain::Disjoint, main) if main.carries() => {}
            (TrainMain::Stacked, MainFact::Published { .. }) if r.carry == Carry::Exact => {}
            (need, MainFact::Disjoint | MainFact::Published { not_disjoint: None }) => {
                return Some(format!(
                    "main: reviewed an earlier main, needs {}",
                    need.as_str()
                ));
            }
            (
                need,
                MainFact::NotCarried(why)
                | MainFact::Published {
                    not_disjoint: Some(why),
                },
            ) => {
                return Some(format!(
                    "main: not carried ({}), needs {}",
                    limits.reason(why),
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
                Exclusion::Contributors => match self.change.contributors.known() {
                    Err(why) => Err(why),
                    Ok(_) => match self.change.authors.known() {
                        Ok(a) => Ok(a.iter().any(|f| f == family)),
                        Err(why) => return Some(unknown("authors", why, limits)),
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
                    return Some(format!("family {} is among {e}", limits.value(family)));
                }
                Err(why) => return Some(unknown(&e.to_string(), why, limits)),
            }
        }
        if !stage.writer_family_counts
            && let Err(why) = self.change.authors.known()
        {
            return Some(unknown("authors", why, limits));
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
                Exclusion::Authors | Exclusion::Signers => Err("names no seats"),
            };
            match hit {
                Ok(false) => {}
                Ok(true) => return Some(format!("seat {} is among {e}", limits.value(seat))),
                Err(why) => return Some(unknown(&e.to_string(), why, limits)),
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
                Fact::Unknown(why) => return Some(unknown("findings", why, limits)),
            }
        }
        None
    }
}
