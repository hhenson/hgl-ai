//! The search of one path: which receipt takes which stage.

use super::Normal;
use super::need::{At, Refused, accepts};
use crate::review_facts::Receipt;
use crate::review_policy::{Path, Policy};

/// How far one path's search got: the stages taken and the first stage it missed.
pub(super) struct Attempt {
    pub taken: Vec<usize>,
    pub refused: Vec<Refused>,
}

/// One path's search: the stages it filled, the nearest miss, or the limit reached.
pub(super) enum Found {
    Holds(Vec<usize>),
    Miss(Attempt),
    Limit,
}

pub(super) struct Search<'a> {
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
    /// `budget`: the most assignments that it tries.
    pub(super) fn new(
        policy: &'a Policy,
        path: &'a Path,
        change: &'a Normal<'a>,
        receipts: &'a [Receipt],
        budget: usize,
    ) -> Self {
        let mut s = Search {
            policy,
            path,
            change,
            receipts,
            candidates: Vec::new(),
            end: path.stage.len(),
            budget,
            cut: false,
        };
        s.candidates = (0..path.stage.len())
            .map(|stage| {
                let at = s.at(stage, None);
                let accepts = accepts(&at);
                (0..receipts.len())
                    .filter(|&i| at.fits(&accepts, &receipts[i]).is_ok())
                    .collect()
            })
            .collect();
        s
    }

    fn at<'b>(&'b self, index: usize, taken: Option<&'b [usize]>) -> At<'b> {
        At {
            policy: self.policy,
            path: self.path,
            index,
            change: self.change,
            receipts: self.receipts,
            taken,
        }
    }

    pub(super) fn run(&mut self) -> Found {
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
                let (_, refused) = self.choices(&taken);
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
    fn choices(&self, taken: &[usize]) -> (Vec<usize>, Vec<Refused>) {
        let at = self.at(taken.len(), Some(taken));
        let accepts = accepts(&at);
        let mut choices = Vec::new();
        let mut refused = Vec::new();
        for (i, r) in self.receipts.iter().enumerate() {
            if self.used(taken, r.seq)
                || choices
                    .iter()
                    .any(|&f: &usize| self.receipts[f].seq == r.seq)
            {
                continue;
            }
            match at.fits(&accepts, r) {
                Ok(()) => choices.push(i),
                Err(cause) => refused.push(Refused {
                    seq: r.seq,
                    seat: r.seat.clone(),
                    cause,
                }),
            }
        }
        // Latest first; the receipts' order breaks a tie.
        choices.sort_by(|&a, &b| {
            self.receipts[b]
                .seq
                .cmp(&self.receipts[a].seq)
                .then(a.cmp(&b))
        });
        (choices, refused)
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
        if taken.len() == self.end {
            return true;
        }
        let (choices, _) = self.choices(taken);
        for i in choices {
            if self.budget == 0 {
                self.cut = true;
                return false;
            }
            self.budget -= 1;
            taken.push(i);
            if self.feasible(taken) && self.assign(taken) {
                return true;
            }
            taken.pop();
            if self.cut {
                return false;
            }
        }
        false
    }
}
