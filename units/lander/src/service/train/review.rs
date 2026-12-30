//! The green gate owns the deadline. Only the missing reviews and their
//! dependants stay out of the next formation, until the gaps close.
use super::*;
use crate::journal::ReviewWait;

impl ReviewWait {
    /// Start at the first green observation, even while old jobs drain.
    pub(super) fn observe(&mut self, now: Time, green_and_missing: bool) {
        if green_and_missing {
            self.since.get_or_insert(now);
        } else {
            self.since = None;
        }
    }

    pub(super) fn deadline(&self, now: Time, minutes: u64) -> Option<Time> {
        let start = self.since.expect("green train missing review");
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

    pub(super) fn exclude(&mut self, missing: BTreeSet<String>) {
        for root in missing {
            self.excluded.entry(root.clone()).or_default().insert(root);
        }
    }

    /// Revisit the whole queue before each formation. A new request may
    /// carry an excluded head or depend on it through an older saved gate.
    /// Propagate each root independently, even against admission order.
    pub(super) async fn extend(
        &mut self,
        queued: &[&LandAsk],
        order: &[Admission],
        gates: &[AskedOn],
        ancestor: impl AsyncFn(&str, &str) -> Result<bool>,
    ) -> Result<()> {
        let mut pending: Vec<_> = queued
            .iter()
            .copied()
            .filter(|a| self.excluded.contains_key(&a.request))
            .collect();
        while let Some(parent) = pending.pop() {
            let roots = self.excluded[&parent.request].clone();
            for &child in queued {
                let id = &child.request;
                if self
                    .excluded
                    .get(id)
                    .is_some_and(|known| roots.is_subset(known))
                {
                    continue;
                }
                if gates
                    .iter()
                    .any(|g| g.request == *id && g.on.contains(&parent.request))
                    || order
                        .iter()
                        .any(|m| m.request == *id && m.overlaps.contains(&parent.pr))
                    || ancestor(&parent.head, &child.head).await?
                {
                    self.excluded
                        .entry(id.clone())
                        .or_default()
                        .extend(roots.iter().cloned());
                    pending.push(child);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::clock::{Clock, ScriptedClock};

    #[test]
    fn draining_jobs_do_not_restart_the_green_clock() -> Result<()> {
        let clock = ScriptedClock::at_epoch();
        let mut wait = ReviewWait::default();
        wait.observe(clock.now(), true);
        clock.advance(seconds(1500));
        let mut wait: ReviewWait = serde_json::from_value(json!(wait))?;
        wait.observe(clock.now(), true);
        assert_eq!(wait.deadline(clock.now(), 20), None);
        wait.observe(clock.now(), false);
        wait.observe(clock.now(), true);
        assert_eq!(
            wait.deadline(clock.now(), 20),
            Some(clock.now() + seconds(1200))
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_singleton_timeout_keeps_queued_and_later_dependants_out() -> Result<()> {
        let member = |pr| formation::tests::member(pr, "alpha").0;
        let (a, b, c, d, free) = (member(1), member(2), member(3), member(4), member(5));
        let mut wait = ReviewWait::default();
        wait.exclude(BTreeSet::from([a.request.clone()]));
        wait.extend(&[&a, &b, &free], &[], &[], async |x, y| {
            Ok(x == a.head && y == b.head)
        })
        .await?;
        assert!(wait.excluded.contains_key(&b.request));
        let gate = AskedOn {
            request: c.request.clone(),
            on: vec![b.request.clone()],
            unit: "alpha".into(),
            platform: "linux-x86_64".into(),
            main: a.head.clone(),
            pending: false,
        };
        let mut wait: ReviewWait = serde_json::from_value(json!(wait))?;
        wait.extend(&[&d, &c, &b, &a, &free], &[], &[gate], async |x, y| {
            Ok(x == c.head && y == d.head)
        })
        .await?;
        assert!(wait.excluded.contains_key(&c.request));
        assert!(wait.excluded.contains_key(&d.request));
        assert!(!wait.excluded.contains_key(&free.request));
        wait.release(&a.request);
        assert!(wait.excluded.is_empty());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn green_wait_survives_replay_and_evicts_only_the_dependency_closure() -> Result<()> {
        let clock = ScriptedClock::at_epoch();
        let mut wait = ReviewWait::default();
        wait.observe(clock.now(), true);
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
        let asks: Vec<_> = (1..=4)
            .map(|pr| formation::tests::member(pr, "alpha").0)
            .collect();
        wait.exclude(missing);
        wait.extend(
            &asks.iter().collect::<Vec<_>>(),
            &gate.members,
            &[],
            async |a, b| Ok(a == first && b == second),
        )
        .await?;
        assert_eq!(
            wait.excluded.keys().map(String::as_str).collect::<Vec<_>>(),
            ["ask-1", "ask-2", "ask-3"]
        );
        wait.release("ask-2");
        assert_eq!(wait.excluded.len(), 3);
        wait.release("ask-1");
        assert!(wait.excluded.is_empty());
        assert_eq!(wait.deadline(clock.now(), 0), None);
        Ok(())
    }
}
