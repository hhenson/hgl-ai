//! The persisted pins own the places. A receipt proves eligibility only.
use super::*;

pub(super) struct Order<'a> {
    // A moved head gets a provisional place until its projection is checked.
    places: BTreeMap<u64, (usize, &'a Target)>,
    pub waiting: BTreeSet<u64>,
}

impl<'a> Order<'a> {
    pub fn new(pins: &'a [Target]) -> Self {
        Self {
            places: pins
                .iter()
                .enumerate()
                .map(|(i, t)| (t.pr, (i, t)))
                .collect(),
            waiting: BTreeSet::new(),
        }
    }

    /// Preserve the unblocked survivors first. A newly required ancestor
    /// displaces its dependents, never the independent cars ahead of it.
    /// Break simultaneous joins by PR number, independent of note order.
    pub fn arrange(&self, targets: &mut [Target], list: &[Candidate]) {
        targets.sort_by_key(|t| (self.places.get(&t.pr).map_or(usize::MAX, |p| p.0), t.pr));
        if list.iter().all(|c| c.predecessors.is_empty()) {
            return;
        }
        for start in 0..targets.len() {
            let rest = &mut targets[start..];
            let next = rest
                .iter()
                .position(|t| {
                    let c = list
                        .iter()
                        .find(|c| c.pr == t.pr)
                        .expect("target from list");
                    !rest.iter().any(|p| c.predecessors.contains(&p.pr))
                })
                .expect("minimum stack rank has no predecessor");
            rest[..=next].rotate_right(1);
        }
    }

    /// Retire only the first changed place. Its removal can change every
    /// later comparison. A blocked prefix gives no proof of tree equality.
    pub fn moved(&mut self, old: &Snapshot, targets: &[Target], report: &Report) -> bool {
        for t in targets {
            let Some(&(_, pin)) = self.places.get(&t.pr) else {
                continue;
            };
            if pin == t {
                continue;
            }
            let before = old
                .positions
                .iter()
                .find(|p| p.pr == t.pr && pin.expected.as_ref() == Some(&p.head));
            let after = report.positions.iter().find(|p| p.pr == t.pr);
            if !matches!((before, after), (Some(a), Some(b)) if a.tree == b.tree) {
                self.places.remove(&t.pr);
                return true;
            }
        }
        false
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
            let pass = match state {
                VerdictState::Pass(raw) => VerdictValue::parse(&raw).is_some_and(|v| {
                    v.recipe == Some(self.recipe) && v.tree.as_ref() == Some(&tree)
                }),
                VerdictState::Fail(_) => false,
                _ => reuse(&tree_verdicts(self.bus, &want, false).await?, &tree).is_some(),
            };
            if !pass {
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
                } else if round.interrupted.is_none() {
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
