//! The persisted pins own the places. A receipt proves eligibility only.
use super::*;

pub(super) struct Order<'a> {
    // A moved head gets a provisional place until its projection is checked.
    places: BTreeMap<u64, (usize, &'a Target)>,
    trees: BTreeMap<u64, &'a str>,
    recovering: bool,
    pub waiting: BTreeSet<u64>,
}

impl<'a> Order<'a> {
    pub fn new(
        targets: &'a [Target],
        positions: &'a [Position],
        interrupted: Option<&'a Record>,
    ) -> Self {
        let (pins, trees) = match interrupted {
            Some(r) => (
                r.targets.as_slice(),
                r.position_trees
                    .iter()
                    .map(|(&pr, t)| (pr, t.as_str()))
                    .collect(),
            ),
            None => (
                targets,
                positions.iter().map(|p| (p.pr, p.tree.as_str())).collect(),
            ),
        };
        Self {
            trees,
            recovering: interrupted.is_some(),
            places: pins
                .iter()
                .enumerate()
                .map(|(i, t)| (t.pr, (i, t)))
                .collect(),
            waiting: BTreeSet::new(),
        }
    }

    /// Legacy queues kept failure IDs after admission. The pre-eviction
    /// checkpoint always has an unsent notice, unlike a completed return.
    /// For new checkpoints only a *later* H1 write can prove readmission.
    pub fn recover(&self, failed: &mut BTreeMap<u64, Failure>, old: &[Target], revision: u64) {
        for (&pr, f) in failed {
            if f.readmitted {
                continue;
            }
            f.readmitted = match f.ejected_at {
                None => f.pending.is_empty() && old.iter().any(|t| t.pr == pr),
                Some(at) => self.recovering && revision > at && self.places.contains_key(&pr),
            };
            f.ejected_at.get_or_insert(revision);
        }
    }

    /// Preserve the unblocked survivors first. A newly required ancestor
    /// displaces its dependents, never the independent cars ahead of it.
    /// Break simultaneous joins by PR number, independent of note order.
    pub fn arrange(&self, targets: &mut Vec<Target>, list: &[Candidate]) {
        targets.sort_by_key(|t| (self.places.get(&t.pr).map_or(usize::MAX, |p| p.0), t.pr));
        if list.iter().all(|c| c.predecessors.is_empty()) {
            return;
        }
        // A queued descendant becomes ineligible when a newly clean
        // predecessor is missing from its prefix. Eject it before admitting
        // the ancestor. It can join behind the ancestor on the next look.
        let mut prefix = BTreeSet::new();
        targets.retain(|t| {
            let c = list
                .iter()
                .find(|c| c.pr == t.pr)
                .expect("target from list");
            if self.places.get(&t.pr).is_some_and(|(_, pin)| *pin == t)
                && !c.predecessors.is_subset(&prefix)
            {
                return false;
            }
            prefix.insert(t.pr);
            true
        });
        prefix.clear();
        for start in 0..targets.len() {
            let rest = &mut targets[start..];
            let Some(next) = rest.iter().position(|t| {
                let c = list
                    .iter()
                    .find(|c| c.pr == t.pr)
                    .expect("target from list");
                c.predecessors.is_subset(&prefix)
            }) else {
                // The remaining cars depend on an open ancestor outside
                // the queue, possibly through another blocked car.
                targets.truncate(start);
                break;
            };
            rest[..=next].rotate_right(1);
            prefix.insert(rest[0].pr);
        }
    }

    /// Retire only the first changed place. Its removal can change every
    /// later comparison. A blocked prefix gives no proof of tree equality.
    pub fn moved(&mut self, targets: &[Target], report: &Report) -> bool {
        for t in targets {
            let Some(&(_, pin)) = self.places.get(&t.pr) else {
                continue;
            };
            if pin == t {
                continue;
            }
            let before = self.trees.get(&t.pr);
            let after = report.positions.iter().find(|p| p.pr == t.pr);
            if !matches!((before, after), (Some(a), Some(b)) if *a == b.tree) {
                self.places.remove(&t.pr);
                return true;
            }
        }
        false
    }
}

impl Snapshot {
    /// Only reuse a projection with identical main, prefix and head. The
    /// caller checks policy and still inspects current builder verdicts.
    pub(super) fn rejected_tail(&self, next: &Snapshot) -> Option<Report> {
        let (last, rest) = next.targets.split_last()?;
        if self.main != next.main
            || self.targets != rest
            || self.positions.len() != rest.len()
            || !self.live_positions.is_empty()
        {
            return None;
        }
        let p = self.failed.get(&last.pr)?.rejected.as_ref()?;
        if last.expected.as_ref() != Some(&p.head)
            || p.base_main.as_ref().unwrap_or(&p.base) != &next.main
            || !p
                .ahead
                .iter()
                .map(|a| (a.pr, Some(&a.head)))
                .eq(rest.iter().map(|t| (t.pr, t.expected.as_ref())))
        {
            return None;
        }
        let mut positions = self.positions.clone();
        positions.push(p.clone());
        Some(Report {
            positions,
            ..Report::default()
        })
    }
}

impl Replacement<'_> {
    /// Admission checks the car by itself on main. The ordinary projected
    /// gate still has to judge its actual place, including all predecessors.
    async fn passed_alone(
        &self,
        candidates: &mut Candidates,
        c: &Candidate,
        main: &str,
    ) -> Result<bool> {
        if c.skip {
            return Ok(true);
        }
        let Some(tree) = candidates.landing_tree(self.repo, &c.head).await? else {
            return Ok(false);
        };
        for name in &self.names {
            let want = Want {
                repo: self.repo,
                pr: c.pr,
                name,
                head: &c.head,
                main,
                recipe: self.recipe,
            };
            // Honor the exact gate key (also legacy and shared dispatches)
            // before trying reuse. Admission always needs a recorded tree.
            let state =
                Box::pin(verdict_for(self.bus, Requests::InspectAhead, None, &want)).await?;
            if matches!(state, VerdictState::Fail(_)) {
                return Ok(false);
            }
            if let VerdictState::Pass(raw) = state
                && let Some(v) = VerdictValue::parse(&raw)
                && let Some(exact) = v.tree
            {
                if v.recipe != Some(self.recipe) || exact != tree {
                    return Ok(false);
                }
                continue;
            }
            // A legacy pass without a tree cannot mask a separate proof.
            if reuse(&tree_verdicts(self.bus, &want, false).await?, &tree).is_none() {
                return Ok(false);
            }
        }
        Ok(!self.names.is_empty())
    }

    pub(super) async fn admit(
        &self,
        round: &mut Round<'_, impl Forge>,
        next: &mut Snapshot,
        order: &mut Order<'_>,
    ) -> Result<()> {
        for c in round.list {
            if let Some(f) = next.failed.get(&c.pr)
                && !f.readmitted
            {
                if (f.head == c.head && f.stream == round.stream && c.seq <= f.through)
                    || !self.passed_alone(round.candidates, c, &next.main).await?
                {
                    if f.pending.is_empty()
                        || f.head != c.head
                        || c.author(self.bus, self.repo).await?.is_none()
                    {
                        continue;
                    }
                    // Only to validate and deliver the retained outbox.
                    order.waiting.insert(c.pr);
                } else {
                    // A checkpoint taken before notification still contains
                    // the failed pin. Only a later H1 write can readmit it.
                    order.places.remove(&c.pr);
                }
            }
            next.targets.push(Target {
                pr: c.pr,
                expected: Some(c.head.clone()),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_distinguishes_legacy_returns_and_interrupted_ejections() {
        let old = [7.into(), 8.into(), 9.into()];
        let mut failed: BTreeMap<u64, Failure> = serde_json::from_str(
            r#"{
                "7":{"seen":["old"]},
                "8":{"seen":["sending"],"pending":{"sending":{}}},
                "9":{"seen":["new"],"ejected_at":42}
            }"#,
        )
        .unwrap();
        let record = Record {
            targets: vec![7.into(), 8.into(), 9.into(), 10.into()],
            ..Record::default()
        };
        let order = Order::new(&old, &[], Some(&record));
        order.recover(&mut failed, &old, 42);
        assert!(failed[&7].readmitted);
        assert!(!failed[&8].readmitted);
        assert!(!failed[&9].readmitted);
        Order::new(&old, &[], None).recover(&mut failed, &old, 43);
        assert!(!failed[&9].readmitted);
        // Only a replacement after the ejection can give #9 a new place.
        let later = Record {
            targets: vec![7.into(), 10.into(), 9.into()],
            ..Record::default()
        };
        Order::new(&old, &[], Some(&later)).recover(&mut failed, &old, 43);
        assert!(!failed[&8].readmitted);
        assert!(failed[&9].readmitted);
    }
}
