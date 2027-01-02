//! The search for the change at fault in a red train, with units or without. A diagnostic
//! prefix is never landed. Keep the original order, halve the unresolved interval and regate
//! the survivors as one group.
//!
//! A member goes back only when the stack that ends with it failed and the one right below it is
//! known green (#6557), in a repository with units and in one without (#6624). Which unit or step
//! failed names nobody: the shared checks and a unit such as `checks` read the whole checkout. A
//! fault that needs two members is so of the later one. The stack below is green by the failed
//! unit if it holds that, and else by its whole gate, as if it had landed first.
use super::*;
use crate::journal::Search;

pub(super) const FAILED: End = End {
    failure: "build_failed",
    kind: "BLOCKED",
};

/// The failure to search with: of the unit that a member touches first, as that can be built
/// alone at the most tips.
fn searched(gate: &TrainGate, mut failures: Vec<plan::TrainFailure>) -> Vec<plan::TrainFailure> {
    let all = gate.members.len();
    failures.sort_by_key(|f| gate.touching(f.unit(), 0, all).first().copied());
    failures
}

/// What the member at fault is told: each failure, and the earlier changes with which alone
/// the same passes. Nobody built this change without those, so it can be at fault by itself.
async fn blame(h: &dyn Hub, gate: &TrainGate, search: &Search, ask: &LandAsk) -> Result<String> {
    let before = &gate.members[..search.good];
    let without = match before {
        [] => String::new(),
        _ => format!(
            " (passes with only {}; fails with this change)",
            some_of(before)
        ),
    };
    let tip = &gate.members[search.bad - 1].staged.merge[..12];
    let mut records = Vec::new();
    for failure in std::iter::once(&search.failure).chain(&search.siblings) {
        records.push((failure, failure.evidence(h).await?));
    }
    Ok(plan::TrainFailure::told(
        &records,
        ask,
        &format!("on train tip {tip}{without}: "),
    ))
}

/// These changes, on a line that also has to have the failed work: of many, the last ones.
fn some_of(members: &[Admission]) -> String {
    let (more, last) = members.split_at(members.len().saturating_sub(8));
    let last: Vec<_> = last.iter().map(|m| format!("#{}", m.staged.pr)).collect();
    match more.len() {
        0 => last.join(", "),
        n => format!("{n} and {}", last.join(", ")),
    }
}

impl Lander {
    /// Return true when the queue changed. Do not publish any more status
    /// from that look after recording a refusal or selecting a new probe.
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn isolate<'f, 'a: 'f>(
        &'f self,
        s: &'f Settings,
        r: &'f Repo,
        remote: &'f Remotes,
        gate: &'f TrainGate,
        train: &'f mut Train,
        candidates: &'f [Candidate<'a>],
        probe: Probe,
    ) -> futures::future::BoxFuture<'f, Result<bool>> {
        Box::pin(self.isolate_inner(s, r, remote, gate, train, candidates, probe))
    }

    #[allow(clippy::too_many_arguments)]
    async fn isolate_inner(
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
            if let Some(batch) = train.live {
                self.check_train_figures(s, repo, batch)
            } else {
                Ok(())
            }
        };
        let (lease, jobs, replies, kept) = {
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
                journal
                    .ahead()
                    .rows
                    .get(gate.width() - 1)
                    .filter(|p| p.member.staged == *gate.tip())
                    .map(|p| p.jobs.clone())
                    .unwrap_or_default(),
            )
        };
        let h = self.hub.as_ref();
        let from_pack = jobs.is_empty()
            && !failures.is_empty()
            && failures.iter().all(|f| {
                kept.iter().any(|job| {
                    job.id == f.request
                        && job.build() == f.build
                        && job.gate.is_some()
                        && job.body["unit"] == f.unit()
                        && crate::builds::platform(&job.body) == f.platform
                })
            });
        for failure in failures.iter().filter(|_| !from_pack) {
            let job = jobs
                .get(&failure.request)
                .filter(|job| job.target() == (failure.unit(), &failure.platform))
                .context("failure does not belong to a saved train request")?;
            if job.build != failure.build {
                let key = format!("doc.builder.build.{}", failure.build);
                let doc = h.doc_get(&key).await?.context("missing train retry")?;
                ensure!(
                    doc.value["id"] == failure.build
                        && cancel::train_retry(&doc.value, repo, gate, &jobs)
                            == Some(&failure.request),
                    "failure does not belong to an automatic train retry"
                );
            }
        }
        let reason = failures
            .first()
            .filter(|_| s.gate.stop_on_failure)
            .map(|f| format!("ended: the gate failed on {}", f.platform));
        let stop = reason
            .as_deref()
            .map(|why| (why, seconds(s.figures.ask_seconds)));
        enabled()?;
        let settled = self
            .cancellations
            .train_ended(&self.hub, repo, gate, &jobs, &replies, stop)
            .await?;
        // The decision retires these requests, and nothing says later what they cost.
        let replies = self.mended(s, r, repo, gate).await?;
        let observed: BTreeSet<_> = failures.iter().map(|f| f.failed_id().to_owned()).collect();
        if !from_pack && settled.as_ref() != Some(&observed) {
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
        let made = self.evidence.read().made();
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
        let failures = searched(gate, failures);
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
        let restart = !previous_current || !search.current(h).await?;
        let through = if restart {
            through
        } else {
            self.train_tail(candidates, through).await?.0
        };
        // Read the limit after the event tail, just before the journal write.
        // A restart or a new probe gets a fresh gate ID. A final refusal
        // can still retire the failed member while new gates are held.
        if train.live.is_some() && (restart || search.good + 1 != search.bad) {
            let batch = Batch::read(h, repo, self.settings.current().figures.batch).await;
            if batch.limit() == 0 {
                train.isolating = Some(batch.held().into());
                return Ok(false);
            }
        }
        if restart {
            enabled()?;
            journal.restart_train(gate).await?;
            return Ok(true);
        }
        let decision = if search.good + 1 == search.bad {
            let Candidate { ask, answered, .. } = &candidates[search.good];
            let why = blame(h, gate, &search, ask).await?;
            let aside = aside::set_aside(ask, &answered.visit, (through, made), &why)?;
            Err((*ask, refused(ask, FAILED, &why, Some(main)), Some(aside)))
        } else {
            // Those of other units and platforms say nothing of a lower tip.
            let siblings = Vec::new();
            Ok(Search { siblings, ..search })
        };
        enabled()?;
        journal.narrow_train(gate, decision).await?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::train::formation::tests::{gated, member, whole};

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
    fn a_probe_builds_the_failed_unit_or_the_whole_gate_of_a_tip_without_it() -> Result<()> {
        let units = ["bravo", "alpha", "kit", "alpha", "bravo", "bravo"];
        let (_, _, mut gate) = gated(&units)?;
        let whole = gate.targets()?;
        assert!(whole.len() > 2, "{whole:?}");
        for (unit, bounds, touching, width) in [
            ("bravo", (0, 6), vec![0, 2, 4, 5], 3),
            ("bravo", (0, 3), vec![0, 2], 1),
            // The one left, the one right below it, and any other that is left then.
            ("bravo", (1, 6), vec![2, 4, 5], 3),
            ("bravo", (3, 6), vec![4, 5], 5),
            ("bravo", (3, 5), vec![4], 4),
            ("alpha", (3, 6), vec![3], 4),
            ("alpha", (0, 6), vec![1, 2, 3], 2),
            ("alpha", (4, 6), vec![], 5),
        ] {
            assert_eq!(gate.touching(unit, bounds.0, bounds.1), touching);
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
        }
        gate.search = Some(search("alpha", (0, 2)));
        assert_eq!(gate.width(), 1);
        assert_eq!(gate.targets()?, gate.members[0].targets);
        gate.search = Some(search("later", (0, 6)));
        assert!(gate.targets().is_err());
        Ok(())
    }

    /// Everybody touches the only unit there.
    #[test]
    fn without_units_the_halves_are_of_all_members_on_the_failed_platform() -> Result<()> {
        let mut gate = whole(6)?;
        let all = gate.targets()?;
        assert_eq!(all[0].platforms.len(), 2);
        for (bounds, width) in [((0, 6), 3), ((0, 3), 1), ((3, 6), 4), ((4, 6), 5)] {
            let mut found = search("bravo", bounds);
            found.failure.unit = None;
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

    /// The line of a refusal is cut at the end, and that has the failed work.
    #[test]
    fn of_many_earlier_changes_the_last_ones_are_named() -> Result<()> {
        let (_, _, mut gate) = gated(&["bravo", "alpha"])?;
        let one = gate.members[0].clone();
        gate.members = (12_001..12_064)
            .map(|pr| {
                let mut member = one.clone();
                member.staged.pr = pr;
                member
            })
            .collect();
        assert_eq!(some_of(&gate.members[..2]), "#12001, #12002");
        let many = some_of(&gate.members);
        assert!(many.starts_with("55 and #12056, "), "{many}");
        assert!(many.ends_with(", #12063") && many.len() < 80, "{many}");
        Ok(())
    }

    /// Whichever of them is told first, the same one is searched with.
    #[test]
    fn a_search_goes_on_with_the_unit_that_is_touched_first() -> Result<()> {
        let (_, _, gate) = gated(&["bravo", "alpha", "later"])?;
        for order in [["later", "alpha", "bravo"], ["bravo", "later", "alpha"]] {
            let found = searched(&gate, order.map(failure).to_vec());
            let units: Vec<_> = found.iter().filter_map(|f| f.unit.as_deref()).collect();
            assert_eq!(units, ["bravo", "alpha", "later"]);
        }
        Ok(())
    }

    #[test]
    fn the_author_is_told_the_step_and_what_the_record_says_of_it() {
        let failed = failure("bravo");
        let (ask, _) = member(7, "bravo");
        let mut record = json!({
            "steps":[{"name":"fmt","status":"pass"}, {"name":"test","status":"fail"}],
            "tests":{"failures":[
                {"step":"test","name":"a::one","message":"left is not right"},
                {"step":"other","name":"b::two","message":"not of this step"}
            ]},
            "errors":[{"step":"test","file":"src/a.rs","message":"no such name"}]
        });
        let said = "step test: a::one: left is not right; src/a.rs: no such name";
        assert_eq!(
            plan::TrainFailure::told(&[(&failed, record.clone())], &ask, ""),
            format!("{failed}: {said}")
        );
        record["tests"] = json!(null);
        record["errors"] = json!([]);
        record["steps"][1]["exit"] = json!(101);
        record["steps"][1]["reason"] = json!("command failed");
        assert_eq!(
            plan::TrainFailure::told(&[(&failed, record.clone())], &ask, ""),
            format!("{failed}: step test: command failed")
        );
        record["steps"][1]["reason"] = json!(null);
        assert_eq!(
            plan::TrainFailure::told(&[(&failed, record.clone())], &ask, ""),
            format!("{failed}: step test: exit code 101")
        );
        record["steps"][1]["exit"] = json!(null);
        assert_eq!(
            plan::TrainFailure::told(&[(&failed, record)], &ask, ""),
            format!("{failed}: step test: no reason or exit code recorded")
        );
        assert_eq!(
            plan::TrainFailure::told(&[(&failed, json!({}))], &ask, ""),
            format!("{failed}: no step is named")
        );
    }

    #[test]
    fn three_failed_steps_share_the_refusal_and_only_the_owners_get_log_commands() {
        let (mut ask, _) = member(7, "bravo");
        ask.issue = Some(12);
        let mut saved = json!(failure("bravo"));
        saved["run"] = json!(["run-1", 4]);
        let failed: plan::TrainFailure = serde_json::from_value(saved).unwrap();
        let message = format!(
            "FAILED   executable  one\n    {}\nFAILED   executable  two\n    why\n\
             FAILED   executable  three\n[the last lines]\nend\n\
             [reasons 5, shown 3; parser 0; block lines 2,2,1; left out: passed lines 0, warnings 0; output: `hgl-ai test log run-1 --step unit`]",
            "x".repeat(LINE)
        );
        let record = json!({
            "repo":"demo", "about":{"issue":12,"pr":7},
            "steps":[{"name":"unit","status":"fail"}, {"name":"fmt","status":"pass"},
                     {"name":"check","status":"fail","reason":"exit 1"},
                     {"name":"doc","status":"fail"}],
            "tests":{"failures":[{"step":"unit","name":"suite","message":message},
                {"step":"doc","name":"case","message":"error: missing link"}]}
        });
        let records = [(&failed, record)];
        let why = plan::TrainFailure::told(&records, &ask, "on train tip 123456789abc: ");
        assert!(why.len() <= LINE, "{why}");
        for text in [
            "tests failed: run-1",
            "step unit: suite:",
            "executable  one",
            "executable  two",
            "(+3 more)",
            "step check: exit 1",
            "step doc: case: error: missing link",
        ] {
            assert!(why.contains(text), "{why}");
        }
        assert!(!why.contains("[the last lines]"), "{why}");
        assert!(!why.contains("executable  three"), "{why}");
        assert!(!why.contains("step fmt"), "{why}");
        assert!(why.ends_with("`hgl-ai test log run-1`"), "{why}");
        ask.issue = Some(13);
        let other = plan::TrainFailure::told(&records, &ask, "");
        assert!(
            other.contains("run-1") && !other.contains("hgl-ai test log"),
            "{other}"
        );
    }

    #[test]
    fn the_compact_refusal_keeps_all_ids_and_names_or_marks_overflow() {
        let (mut ask, _) = member(7, "bravo");
        ask.issue = Some(12);
        let failures: Vec<_> = (0..3)
            .map(|n| {
                let mut saved = json!(failure("bravo"));
                saved["run"] = json!([format!("20261220-090000-ab000{n}"), 4]);
                serde_json::from_value::<plan::TrainFailure>(saved).unwrap()
            })
            .collect();
        let names = ["unit", "contracts", "check", "fmt"];
        let steps: Vec<_> = names
            .iter()
            .map(|name| json!({"name":name,"status":"fail","reason":"exit 1"}))
            .collect();
        let message =
            "bad\nwrong\nextra\n[reasons 3, shown 3; parser 0; block lines 1,1,1; output: LOG]";
        let mut records: Vec<_> = failures
            .iter()
            .map(|f| {
                (
                    f,
                    json!({"repo":"demo", "about":{"issue":12}, "steps":steps,
                        "tests":{"failures":[{"step":"fmt","name":"t","message":message}]}}),
                )
            })
            .collect();
        let why = plan::TrainFailure::told(&records, &ask, "");
        assert!(why.len() <= LINE && !why.contains("omitted"), "{why}");
        let commands: Vec<_> = why.split('`').skip(1).step_by(2).collect();
        let expected: Vec<_> = failures
            .iter()
            .map(|f| format!("hgl-ai test log {}", f.failed_id()))
            .collect();
        assert_eq!(commands, expected, "{why}");
        assert_eq!(why.matches("bad; wrong (+1 more)").count(), 3, "{why}");
        assert_eq!(why.matches("exit 1").count(), 9, "{why}");
        for name in names {
            assert_eq!(why.matches(name).count(), 3, "{why}");
        }
        // The first name fits alone at 400 characters, but would crowd out
        // the next run's heading. A name longer than the line never fits.
        for length in [400, LINE] {
            records[0].1["steps"][0]["name"] = json!("x".repeat(length));
            let why = plan::TrainFailure::told(&records, &ask, "");
            assert!(
                why.len() <= LINE && why.ends_with("[more failures omitted]"),
                "{why}"
            );
            assert!(!why.contains("xxx"), "{why}");
            assert_eq!(why.matches("fmt").count(), 3, "{why}");
            for command in &expected {
                assert!(why.contains(&format!("`{command}`")), "{why}");
            }
        }
        let mut oversized = failures[1].clone();
        oversized.unit = Some("x".repeat(LINE));
        records[1].0 = &oversized;
        records[1].1["steps"][0]["name"] = json!("orphan");
        let why = plan::TrainFailure::told(&records, &ask, "");
        assert!(
            !why.contains("orphan") && !why.contains(&expected[1]),
            "{why}"
        );
        assert_eq!(why.matches("fmt").count(), 2, "{why}");
        assert!(why.contains(&expected[2]), "{why}");
    }

    #[tokio::test(start_paused = true)]
    async fn blame_reserves_the_names_and_log_commands_across_siblings() -> Result<()> {
        let (_, _, gate) = gated(&["alpha", "bravo"])?;
        let (mut ask, _) = member(2, "bravo");
        ask.issue = Some(12);
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        let mut search = search("bravo", (1, 2));
        let long = "x".repeat(90);
        for (i, unit) in ["bravo", "alpha"].into_iter().enumerate() {
            let build = format!("20261220-080000-ab000{i}");
            let run = format!("20261220-090000-ab000{i}");
            let built = hub
                .connect("builder")
                .doc_create(&format!("doc.builder.build.{build}"), json!({"id":build}))
                .await?;
            let record = json!({
                "repo":"demo", "id":run, "build":build, "about":{"issue":12},
                "steps":[{"name":if i == 0 { &long } else { "unit" }, "status":"fail",
                          "reason":"a".repeat(LINE)},
                         {"name":"doc","status":"fail","reason":"failed"}]
            });
            let tested = hub
                .connect("tester")
                .doc_create(&format!("doc.tester.run.{run}"), record)
                .await?;
            let mut saved = json!(failure(unit));
            saved["build"] = json!(build);
            saved["build_revision"] = json!(built.0);
            saved["run"] = json!([run, tested.0]);
            let failure = serde_json::from_value(saved)?;
            if i == 0 {
                search.failure = failure;
            } else {
                search.siblings.push(failure);
            }
        }
        let why = blame(&hub.connect("lander"), &gate, &search, &ask).await?;
        assert!(
            why.len() <= LINE && why.starts_with("on train tip"),
            "{why}"
        );
        assert!(
            why.contains(&format!("step {long}:")) && why.contains("step unit:"),
            "{why}"
        );
        assert_eq!(why.matches("step doc:").count(), 2, "{why}");
        for id in ["20261220-090000-ab0000", "20261220-090000-ab0001"] {
            assert!(why.contains(&format!("tests failed: {id}")), "{why}");
            assert!(why.contains(&format!("hgl-ai test log {id}")), "{why}");
        }
        Ok(())
    }
}
