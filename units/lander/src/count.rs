//! What became of the first landing attempts of a repository (#2410). More
//! than one in ten refused by the hub goes back to the architect. An attempt
//! that failed with no reason given counts against that limit too: a refusal
//! under the receiver's locks does not reach the lander. One of which nobody
//! knows whether it was pushed does not.
use crate::{
    attempt::{Passed, Refusal},
    redact::redact,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Fate {
    Landed,
    /// The hub had gone past this bound place.
    Hub(Passed),
    /// Refused, for this other reason.
    Other(String),
    /// It did not land and no reason came. The forge's log has the reason
    /// under the attempt's nonce.
    Unknown,
    /// It did not land, and the lander that made it is gone or lost its lease:
    /// it is not known whether it was pushed.
    Lost,
}

impl Fate {
    /// Of an attempt that was pushed and did not land. `chars`: how much of the
    /// forge's reason is kept.
    pub fn refused(refusal: Option<Refusal>, chars: usize) -> Self {
        match refusal {
            None => Self::Unknown,
            Some(Refusal { hub: Some(at), .. }) => Self::Hub(at),
            Some(r) => Self::Other(redact(&r.reason).chars().take(chars).collect()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Attempted {
    nonce: String,
    outcome: Fate,
}

/// In the order pushed. Saved with the settlement of each attempt.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Counted(Vec<Attempted>);

impl Counted {
    /// Of the rows that could be read.
    pub(crate) fn of(rows: Vec<Attempted>) -> Self {
        Self(rows)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Only the `first` attempts count.
    pub fn add(&mut self, nonce: &str, outcome: Fate, first: u32) {
        if self.0.len() < first as usize && self.0.iter().all(|a| a.nonce != nonce) {
            self.0.push(Attempted {
                nonce: nonce.into(),
                outcome,
            });
        }
    }

    pub fn outcomes(&self) -> impl Iterator<Item = &Fate> {
        self.0.iter().map(|a| &a.outcome)
    }

    /// Whether more than `percent` of the `first` attempts were refused by
    /// the hub, or for a reason that is not known.
    pub fn over(&self, first: u32, percent: u32) -> bool {
        let hub = |o: &&Fate| matches!(o, Fate::Hub(_) | Fate::Unknown);
        let hub = self.outcomes().filter(hub).count() as u64;
        hub * 100 > u64::from(first) * u64::from(percent)
    }

    pub fn line(&self, first: u32) -> String {
        let (mut landed, mut other) = (0, 0);
        let (mut unknown, mut lost) = (Vec::new(), Vec::new());
        let mut hub = BTreeMap::<_, u32>::new();
        for a in &self.0 {
            match &a.outcome {
                Fate::Landed => landed += 1,
                Fate::Other(_) => other += 1,
                Fate::Unknown => unknown.push(a.nonce.as_str()),
                Fate::Lost => lost.push(a.nonce.as_str()),
                Fate::Hub(at) => *hub.entry(at.subject.as_str()).or_default() += 1,
            }
        }
        let refused: u32 = hub.values().sum();
        let mut line = format!(
            "{} of the first {first} attempts: {landed} landed, {refused} refused by the hub",
            self.0.len()
        );
        if !hub.is_empty() {
            let subjects: Vec<_> = hub.iter().map(|(s, n)| format!("{s} {n}")).collect();
            line += &format!(" ({})", subjects.join(", "));
        }
        line += &format!(", {other} for another reason, {} unknown", unknown.len());
        if !unknown.is_empty() {
            line += &format!(" (nonce {})", unknown.join(", "));
        }
        if !lost.is_empty() {
            let (n, nonces) = (lost.len(), lost.join(", "));
            line += &format!(", {n} not known whether pushed (nonce {nonces})");
        }
        line
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(subject: &str) -> Fate {
        Fate::Hub(Passed {
            stream: "EVT".into(),
            subject: subject.into(),
            after: 1,
            found: 2,
        })
    }

    #[test]
    fn only_the_first_attempts_count_and_each_once() {
        let mut c = Counted::default();
        for n in ["a", "a", "b", "c"] {
            c.add(n, Fate::Landed, 2);
        }
        assert_eq!(c.outcomes().count(), 2);
        // A larger figure goes on counting.
        c.add("d", at("evt.builder.built"), 3);
        assert_eq!(c.outcomes().last(), Some(&at("evt.builder.built")));
    }

    #[test]
    fn an_unknown_reason_is_kept_apart_and_counts_against_the_hub() {
        let mut c = Counted::default();
        c.add("a", Fate::Landed, 20);
        c.add("b", at("evt.bridge.turn"), 20);
        c.add("c", Fate::Other("the branch moved".into()), 20);
        c.add("d", Fate::Unknown, 20);
        assert!(!c.over(20, 10));
        assert_eq!(
            c.line(20),
            "4 of the first 20 attempts: 1 landed, 1 refused by the hub (evt.bridge.turn 1), \
             1 for another reason, 1 unknown (nonce d)"
        );
        c.add("e", Fate::Unknown, 20);
        assert!(c.over(20, 10));
        assert!(!c.over(20, 15));
    }

    #[test]
    fn an_attempt_that_was_perhaps_never_pushed_is_no_refusal_of_the_hub() {
        let mut c = Counted::default();
        for n in ["a", "b", "c"] {
            c.add(n, Fate::Lost, 20);
        }
        assert!(!c.over(20, 10));
        assert_eq!(
            c.line(20),
            "3 of the first 20 attempts: 0 landed, 0 refused by the hub, 0 for another reason, \
             0 unknown, 3 not known whether pushed (nonce a, b, c)"
        );
    }

    #[test]
    fn a_reason_is_kept_up_to_the_figure() {
        let refusal = Refusal {
            nonce: None,
            reason: "the branch moved".into(),
            hub: None,
        };
        let kept = Fate::refused(Some(refusal), 10);
        assert_eq!(kept, Fate::Other("the branch".into()));
        assert_eq!(Fate::refused(None, 10), Fate::Unknown);
    }
}
