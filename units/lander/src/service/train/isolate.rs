//! The search for the change at fault in a red train, with units or without. A diagnostic
//! prefix is never landed. Keep the original order, halve the unresolved interval and regate
//! the survivors as one group.
//!
//! Only the members that touch the failed unit are suspects, and a probe builds that unit on
//! that platform alone. A repository without units is one unit that everybody touches. The
//! search ends at the first member with which the stack is red, so a fault that needs two of
//! them is of the later one. No member goes back without a build that shows it: either the
//! failed gate had no other suspect, or a probe parted it from them.
use super::*;
use crate::journal::Search;

pub(super) const FAILED: End = End {
    failure: "build_failed",
    kind: "BLOCKED",
};

/// The members that a failure leaves no choice about, each with what
/// failed. `search`: its bounds, and every failure at the upper one.
fn alone<'a>(gate: &TrainGate, search: &'a Search) -> BTreeMap<usize, Vec<&'a plan::TrainFailure>> {
    let mut found = BTreeMap::<_, Vec<_>>::new();
    for failure in std::iter::once(&search.failure).chain(&search.siblings) {
        if let [only] = gate.suspects(failure.unit(), search.good, search.bad)[..] {
            found.entry(only).or_default().push(failure);
        }
    }
    found
}

/// What a member at fault is told: each failure, and the earlier changes with which alone
/// the same passes. Nobody built this change without those, so it can be at fault by itself.
async fn blame(
    h: &dyn Hub,
    gate: &TrainGate,
    search: &Search,
    index: usize,
    failed: &[&plan::TrainFailure],
) -> Result<String> {
    let mut why = Vec::new();
    for failure in failed {
        let told = failure.told(&failure.evidence(h).await?);
        why.push(format!("{failure}, {told}"));
    }
    let suspects = |good, bad| gate.suspects(search.failure.unit(), good, bad);
    // Only the last one of a search has a pass right before it.
    let proven = search.good > 0 && suspects(search.good, index).is_empty();
    let before: Vec<_> = suspects(0, if proven { index } else { 0 })
        .into_iter()
        .map(|i| format!("#{}", gate.members[i].staged.pr))
        .collect();
    let without = match &before[..] {
        [] => String::new(),
        _ => format!(
            " (it passes with only the changes before this one, {}: this change fails by \
             itself or together with those)",
            before.join(", ")
        ),
    };
    let tip = &gate.members[search.bad - 1].staged.merge[..12];
    Ok(format!("on train tip {tip}{without}: {}", why.join(". ")))
}

impl Lander {
    /// Return true when the queue changed. Do not publish any more status
    /// from that look after recording a refusal or selecting a new probe.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn isolate(
        &self,
        s: &Settings,
        r: &Repo,
        remote: &Remotes,
        gate: &TrainGate,
        train: &mut Train,
        candidates: &[Candidate<'_>],
        probe: Probe,
    ) -> Result<bool> {
        let Probe { failures, passes } = probe;
        let first = candidates.first().context("empty train")?.ask;
        let repo = &first.repo;
        let enabled = || {
            if train.live {
                self.check_train_enabled(repo)
            } else {
                Ok(())
            }
        };
        let (lease, jobs, replies) = {
            let mut slot = r.slot.lock().await;
            let journal = self.journal(&mut slot, repo, &s.figures).await?;
            journal.refresh().await?;
            ensure!(
                journal.train_gate() == Some(gate),
                "train changed before isolation"
            );
            (
                journal.lease_token().to_owned(),
                journal.train_jobs().clone(),
                journal.train_answers().clone(),
            )
        };
        for failure in &failures {
            ensure!(
                jobs.get(&failure.request).is_some_and(
                    |job| job.build == failure.build && job.platform == failure.platform
                ),
                "failure does not belong to a saved train request"
            );
        }
        let reason = failures
            .first()
            .filter(|_| s.gate.stop_on_failure)
            .map(|f| format!("ended: the gate failed on {}", f.platform));
        let stop = reason
            .as_deref()
            .map(|why| (why, seconds(s.figures.ask_seconds)));
        let h = self.hub.as_ref();
        enabled()?;
        let settled = self
            .cancellations
            .train_ended(h, repo, gate, &jobs, &replies, stop)
            .await?;
        let observed: BTreeSet<_> = failures.iter().map(|f| f.failed_id().to_owned()).collect();
        if settled.as_ref() != Some(&observed) {
            train.isolating =
                Some("waiting for the other train jobs before isolating the failure".into());
            return Ok(false);
        }

        // Settlement can outlive an entire visit, even when a branch
        // returns to the same SHA without replacing the queue entry.
        for c in candidates {
            let fresh = remote.ask(Some((c.ask.pr, &c.answered.issues))).await?;
            ensure!(
                fresh.receiver == c.answered.receiver
                    && fresh.source.is_some_and(|v| v.head == c.ask.head
                        && v.visit == c.answered.visit
                        && v.facts == c.answered.facts),
                "train visit changed during isolation"
            );
        }
        let made = self.history.lock().await.made();
        let main = &gate.members[0].staged.main;
        ensure!(
            remote.ws.remote_ref(&remote.forge, MAIN).await?.as_ref() == Some(main),
            "main moved during train isolation"
        );
        let mut slot = r.slot.lock().await;
        let journal = self.journal(&mut slot, repo, &s.figures).await?;
        journal.refresh().await?;
        ensure!(
            journal.lease_token() == lease
                && journal.train_jobs() == &jobs
                && journal.train_answers() == &replies
                && journal.train_gate() == Some(gate)
                && candidates.len() == gate.members.len()
                && candidates
                    .iter()
                    .zip(&gate.members)
                    .all(|(c, m)| c.answered.visit == m.visit
                        && journal.queue().asks().contains(c.ask)),
            "train changed during isolation"
        );
        let through = candidates
            .iter()
            .map(|c| c.view.through)
            .min()
            .context("missing history")?;
        let search = if let Some(failure) = failures.first() {
            Search {
                good: gate.search.as_ref().map_or(0, |search| search.good),
                bad: gate.width(),
                failure: failure.clone(),
                siblings: failures[1..].to_vec(),
                passed: gate
                    .search
                    .as_ref()
                    .map(|s| s.passed.clone())
                    .unwrap_or_default(),
            }
        } else {
            let mut search = gate.search.clone().context("no failing upper bound")?;
            search.good = gate.width();
            search.passed.clear();
            for pass in passes {
                for (key, revision) in pass.records {
                    ensure!(
                        search
                            .passed
                            .insert(key, revision.0)
                            .is_none_or(|r| r == revision.0),
                        "probe records disagree"
                    );
                }
            }
            search
        };
        let previous_current = match &gate.search {
            Some(previous) => previous.current(h).await?,
            None => true,
        };
        if !previous_current || !search.current(h).await? {
            let mut full = gate.clone();
            full.restart();
            enabled()?;
            journal
                .save_train(journal.train().to_vec(), Some(full))
                .await?;
            return Ok(true);
        }
        let through = self.train_tail(candidates, through).await?;
        let mut first = None;
        for (index, failed) in alone(gate, &search) {
            let why = blame(h, gate, &search, index, &failed).await?;
            let Candidate { ask, answered, .. } = &candidates[index];
            enabled()?;
            // Saved before the refusal, so a crash between them takes nobody again.
            self.set_aside(ask, &answered.visit, (through, made), &why)
                .await?;
            first.get_or_insert((*ask, refused(ask, FAILED, &why, Some(main))));
        }
        // The others that are set aside end at the next look.
        let decision = first.map_or_else(
            || {
                let siblings = Vec::new();
                Ok(Search { siblings, ..search })
            },
            Err,
        );
        enabled()?;
        journal.narrow_train(gate, decision).await?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::train::formation::tests::{gated, whole};

    fn failure(unit: &str) -> plan::TrainFailure {
        serde_json::from_value(json!({
            "unit":unit, "platform":"linux-x86_64", "request":"gate-1",
            "build":"20261220-080000-ab0001", "build_revision":3, "run":null
        }))
        .unwrap()
    }

    fn search(unit: &str, (good, bad): (usize, usize)) -> Search {
        Search {
            good,
            bad,
            failure: failure(unit),
            siblings: vec![],
            passed: BTreeMap::new(),
        }
    }

    /// The third is the kit, which has every unit.
    #[test]
    fn a_probe_ends_at_a_member_of_the_failed_unit_and_builds_that_alone() -> Result<()> {
        let units = ["bravo", "alpha", "kit", "alpha", "bravo", "bravo"];
        let (_, _, mut gate) = gated(&units)?;
        let whole = gate.targets()?;
        assert!(whole.len() > 2, "{whole:?}");
        for (unit, bounds, suspects, width) in [
            ("bravo", (0, 6), vec![0, 2, 4, 5], 3),
            ("bravo", (0, 3), vec![0, 2], 1),
            ("bravo", (3, 6), vec![4, 5], 5),
            ("alpha", (0, 6), vec![1, 2, 3], 2),
            ("alpha", (2, 6), vec![2, 3], 3),
        ] {
            assert_eq!(gate.suspects(unit, bounds.0, bounds.1), suspects);
            gate.search = Some(search(unit, bounds));
            assert_eq!(gate.width(), width, "{unit} {bounds:?}");
            let [target] = &gate.targets()?[..] else {
                panic!("{unit}");
            };
            assert_eq!(
                (&*target.unit, &target.platforms[..]),
                (unit, &["linux-x86_64".into()][..])
            );
            // The rest of the gate stays what it is.
            assert_eq!(gate.whole()?, whole);
            assert!(alone(&gate, gate.search.as_ref().unwrap()).is_empty());
        }
        gate.search = Some(search("later", (0, 6)));
        assert!(gate.targets().is_err());
        Ok(())
    }

    /// Everybody is a suspect there, and nobody goes back before a build parts the last two.
    #[test]
    fn without_units_the_halves_are_of_all_members_on_the_failed_platform() -> Result<()> {
        let mut gate = whole(6)?;
        let all = gate.targets()?;
        assert_eq!(all[0].platforms.len(), 2);
        for (bounds, width, only) in [
            ((0, 6), 3, None),
            ((0, 3), 1, None),
            ((3, 6), 4, None),
            ((4, 6), 5, None),
            ((0, 1), 1, Some(0)),
            ((5, 6), 6, Some(5)),
        ] {
            let mut found = search("bravo", bounds);
            found.failure.unit = None;
            let named: Vec<_> = alone(&gate, &found).into_keys().collect();
            assert_eq!(named, Vec::from_iter(only), "{bounds:?}");
            gate.search = Some(found);
            assert_eq!(gate.width(), width, "{bounds:?}");
            let [target] = &gate.targets()?[..] else {
                panic!("{bounds:?}");
            };
            assert_eq!(target.unit, plan::REPOSITORY);
            assert_eq!(target.platforms, ["linux-x86_64"]);
            assert_eq!(gate.whole()?, all);
        }
        gate.search.as_mut().unwrap().failure.platform = "windows-x86_64".into();
        assert!(gate.targets().is_err());
        Ok(())
    }

    #[test]
    fn each_failure_with_one_suspect_names_it() -> Result<()> {
        let (_, _, gate) = gated(&["bravo", "alpha", "alpha", "later"])?;
        let mut found = search("bravo", (0, 4));
        found.siblings = vec![failure("alpha"), failure("later"), failure("later")];
        let named: Vec<_> = alone(&gate, &found)
            .into_iter()
            .map(|(i, failed)| (i, failed.len()))
            .collect();
        assert_eq!(named, [(0, 1), (3, 2)]);
        // The first of the two passes, so it is the other one.
        let found = search("alpha", (2, 3));
        assert_eq!(alone(&gate, &found).into_keys().collect::<Vec<_>>(), [2]);
        Ok(())
    }

    #[test]
    fn the_author_is_told_the_step_and_what_the_record_says_of_it() {
        let failed = failure("bravo");
        let mut record = json!({
            "steps":[{"name":"fmt","status":"pass"}, {"name":"test","status":"fail"}],
            "tests":{"failures":[
                {"step":"test","name":"a::one","message":"left is not right"},
                {"step":"other","name":"b::two","message":"not of this step"}
            ]},
            "errors":[{"step":"test","file":"src/a.rs","message":"no such name"}]
        });
        let said = "step test: a::one: left is not right; src/a.rs: no such name";
        assert_eq!(failed.told(&record), said);
        record["tests"] = json!(null);
        record["errors"] = json!([]);
        record["steps"][1]["reason"] = json!("exit code 101");
        assert_eq!(failed.told(&record), "step test: exit code 101");
        assert_eq!(failed.told(&json!({})), "no step is named");
    }
}
