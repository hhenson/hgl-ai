//! A root recipe edit needs its own gate. Hold its standalone plan while
//! looking for a prefix that can land before it on published main.
use super::*;
use crate::builds::changes_recipe;

pub(super) struct Solo<'a> {
    first: Train,
    member: Admission,
    tip: Tip,
    candidate: Candidate<'a>,
    queue: Behind<'a>,
}

struct Behind<'a> {
    blocked: Vec<&'a LandAsk>,
    paths: BTreeSet<String>,
    others: usize,
    limits: (usize, u32),
}

impl<'a> Solo<'a> {
    pub(super) fn hold(
        train: &mut Train,
        mut member: Admission,
        tip: Tip,
        candidate: Candidate<'a>,
        waited: u32,
        limits: (usize, u32),
    ) -> Self {
        let first = std::mem::replace(
            train,
            Train {
                live: train.live,
                dispatch: train.dispatch,
                gate: train.gate,
                plan_only: train.plan_only,
                ..Train::default()
            },
        );
        member.recipe_wait = Some(waited);
        Self {
            queue: Behind {
                paths: first.paths[0].clone(),
                blocked: vec![candidate.ask],
                others: 0,
                limits,
            },
            first,
            member,
            tip,
            candidate,
        }
    }

    pub(super) async fn can_pass(
        &mut self,
        ws: &GitWorkspace,
        gates: &[AskedOn],
        ask: &'a LandAsk,
        change: &Changes,
        eligible: bool,
    ) -> Result<bool> {
        self.queue
            .can_pass(gates, ask, change, eligible, async |head| {
                ws.is_ancestor(head, &ask.head).await
            })
            .await
    }

    /// Keep the edit first among the waiting admissions, just after the
    /// selected gate. On a short queue use the original standalone plan.
    pub(super) fn select(
        mut self,
        train: &mut Train,
        ready: &mut Vec<Admission>,
        plans: &mut Vec<Tip>,
        candidates: &mut Vec<Candidate<'a>>,
    ) {
        if self.queue.should_wait(self.member.recipe_wait.unwrap_or(0)) && !candidates.is_empty() {
            ready.insert(candidates.len(), self.member);
        } else {
            self.member.recipe_wait = None;
            *train = self.first;
            ready.insert(0, self.member);
            *plans = vec![self.tip];
            *candidates = vec![self.candidate];
        }
    }
}

impl<'a> Behind<'a> {
    fn should_wait(&self, waited: u32) -> bool {
        self.others >= self.limits.0 && waited < self.limits.1
    }

    /// A saved predecessor, a stacked head or a shared path keeps the
    /// later ask behind the edit. Carry that restriction through its
    /// dependants too. A whole-repository gate's exact-main requirement
    /// is satisfied by building the selected prefix on published main.
    async fn can_pass(
        &mut self,
        gates: &[AskedOn],
        ask: &'a LandAsk,
        change: &Changes,
        eligible: bool,
        ancestor: impl AsyncFn(&str) -> Result<bool>,
    ) -> Result<bool> {
        let mut blocked = !self.paths.is_disjoint(&change.paths)
            || gates.iter().any(|gate| {
                gate.request == ask.request
                    && self.blocked.iter().any(|a| gate.on.contains(&a.request))
            });
        if !blocked {
            for earlier in &self.blocked {
                if ancestor(&earlier.head).await? {
                    blocked = true;
                    break;
                }
            }
        }
        if blocked {
            self.blocked.push(ask);
            self.paths.extend(change.paths.iter().cloned());
        } else if eligible && !changes_recipe(&change.paths) {
            self.others += 1;
        }
        Ok(!blocked)
    }
}

pub(super) fn reason(waited: u32, (others, trains): (usize, u32)) -> String {
    format!(
        "root recipe change needs its own gate. Waiting for fewer than {others} other ready \
         changes or {trains} trains to land ahead of it ({waited} so far)"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::train::formation::tests::member;

    fn behind(first: &LandAsk) -> Behind<'_> {
        let figures = Figures::default();
        Behind {
            blocked: vec![first],
            paths: BTreeSet::from(["tests.toml".into()]),
            others: 0,
            limits: (
                figures.recipe_min_others as usize,
                figures.recipe_max_trains,
            ),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_recipe_waits_for_seventeen_but_goes_before_three_or_after_two_trains() -> Result<()>
    {
        let (first, _) = member(1, plan::REPOSITORY);
        let mut queue = behind(&first);
        let others: Vec<_> = (2..=18).map(|pr| member(pr, plan::REPOSITORY)).collect();
        for (ask, judged) in &others {
            assert!(
                queue
                    .can_pass(
                        &[],
                        ask,
                        judged.change.as_ref().unwrap(),
                        true,
                        async |_| Ok(false)
                    )
                    .await?
            );
            assert_eq!(queue.should_wait(0), ask.pr >= 5);
        }
        assert_eq!(queue.others, 17);
        assert!(queue.should_wait(1));
        assert!(!queue.should_wait(2));
        assert_eq!(
            reason(1, queue.limits),
            "root recipe change needs its own gate. Waiting for fewer than 4 other ready changes or 2 trains to land ahead of it (1 so far)"
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn saved_predecessors_and_their_dependants_stay_behind_the_edit() -> Result<()> {
        let (first, _) = member(1, plan::REPOSITORY);
        let mut queue = behind(&first);
        let (second, judged) = member(2, "alpha");
        let gate = AskedOn {
            request: second.request.clone(),
            unit: "alpha".into(),
            platform: "linux-x86_64".into(),
            main: first.head.clone(),
            on: vec![first.request.clone()],
            pending: false,
        };
        assert!(
            !queue
                .can_pass(
                    &[gate],
                    &second,
                    judged.change.as_ref().unwrap(),
                    true,
                    async |_| unreachable!()
                )
                .await?
        );
        let (third, judged) = member(3, "bravo");
        assert!(
            !queue
                .can_pass(
                    &[],
                    &third,
                    judged.change.as_ref().unwrap(),
                    true,
                    async |head| Ok(head == second.head)
                )
                .await?
        );
        let (fourth, judged) = member(4, "bravo");
        assert!(
            !queue
                .can_pass(
                    &[],
                    &fourth,
                    judged.change.as_ref().unwrap(),
                    true,
                    async |_| unreachable!()
                )
                .await?
        );
        assert_eq!(queue.others, 0);
        Ok(())
    }
}
