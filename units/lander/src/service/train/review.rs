//! The green gate owns the deadline. Only the missing reviews and their
//! dependants stay out of the next formation, until the gaps close.
use super::*;
use crate::journal::ReviewWait;

impl ReviewWait {
    pub(super) fn deadline(&mut self, now: Time, minutes: u64) -> Option<Time> {
        let start = *self.since.get_or_insert(now);
        let due = start + seconds(minutes.saturating_mul(60).min(u32::MAX as u64) as u32);
        (now < due).then_some(due)
    }

    pub(super) fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.excluded.retain(|request, roots| {
            roots.retain(|root| keep(root));
            keep(request) && !roots.is_empty()
        });
    }

    pub(super) fn release(&mut self, request: &str) {
        self.excluded.retain(|_, roots| {
            roots.remove(request);
            !roots.is_empty()
        });
    }

    pub(super) async fn exclude(
        &mut self,
        members: &[Admission],
        missing: &BTreeSet<String>,
        gates: &[AskedOn],
        ancestor: impl AsyncFn(&str, &str) -> Result<bool>,
    ) -> Result<()> {
        for (index, member) in members.iter().enumerate() {
            let id = &member.request;
            let mut roots = BTreeSet::new();
            if missing.contains(id) {
                roots.insert(id.clone());
            }
            for previous in &members[..index] {
                let Some(blockers) = self.excluded.get(&previous.request) else {
                    continue;
                };
                if member.overlaps.contains(&previous.staged.pr)
                    || gates
                        .iter()
                        .any(|g| g.request == *id && g.on.contains(&previous.request))
                    || ancestor(&previous.staged.head, &member.staged.head).await?
                {
                    roots.extend(blockers.iter().cloned());
                }
            }
            if !roots.is_empty() {
                self.excluded.insert(id.clone(), roots);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::clock::{Clock, ScriptedClock};

    #[tokio::test(start_paused = true)]
    async fn green_wait_survives_replay_and_evicts_only_the_dependency_closure() -> Result<()> {
        let clock = ScriptedClock::at_epoch();
        let mut wait = ReviewWait::default();
        let end = clock.now() + seconds(1200);
        assert_eq!(wait.deadline(clock.now(), 20), Some(end));
        clock.advance(seconds(1199));
        let mut wait: ReviewWait = serde_json::from_value(json!(wait))?;
        assert_eq!(wait.deadline(clock.now(), 20), Some(end));
        clock.advance(seconds(1));
        assert_eq!(wait.deadline(clock.now(), 20), None);
        let (_, _, gate) = formation::tests::gated(&["alpha", "bravo", "bravo", "delta"])?;
        let missing = BTreeSet::from(["ask-1".into()]);
        let first = &gate.members[0].staged.head;
        let second = &gate.members[1].staged.head;
        wait.exclude(&gate.members, &missing, &[], async |a, b| {
            Ok(a == first && b == second)
        })
        .await?;
        assert_eq!(
            wait.excluded.keys().map(String::as_str).collect::<Vec<_>>(),
            ["ask-1", "ask-2", "ask-3"]
        );
        wait.release("ask-2");
        assert_eq!(wait.excluded.len(), 3);
        wait.release("ask-1");
        assert!(wait.excluded.is_empty());
        assert_eq!(ReviewWait::default().deadline(clock.now(), 0), None);
        Ok(())
    }
}
