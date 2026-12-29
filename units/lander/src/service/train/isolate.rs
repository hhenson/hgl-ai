//! A diagnostic prefix is never landed. Keep the original order, halve
//! the unresolved interval and regate the survivors as one group.
//!
//! In a unit train a member goes back only when the stack that ends with it failed and the one
//! right below it is known green (#6557). Which unit failed names nobody: the shared checks and
//! a unit such as `checks` read the whole checkout. A fault that needs two members is so of the
//! later one. The stack below is green by the failed unit if it holds that, and else by its
//! whole gate, as if it had landed first.
use super::*;
use crate::journal::{Search, SetAside};

pub(super) const FAILED: End = End {
    failure: "build_failed",
    kind: "BLOCKED",
};

/// The failure to search with: of the unit that a member touches first, as that can be built
/// alone at the most tips.
fn searched(gate: &TrainGate, mut failures: Vec<plan::TrainFailure>) -> Vec<plan::TrainFailure> {
    let first = |f: &plan::TrainFailure| {
        let unit = f.unit.as_deref()?;
        gate.touching(unit, 0, gate.members.len()).first().copied()
    };
    failures.sort_by_key(first);
    failures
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
    // Only the last one of a search has a pass right before it.
    let before = &gate.members[..if search.good == index { index } else { 0 }];
    let without = match before {
        [] => String::new(),
        _ => format!(
            " (it passes with only the changes before this one, {}: this change fails by \
             itself or together with those)",
            some_of(before)
        ),
    };
    let tip = &gate.members[search.bad - 1].staged.merge[..12];
    Ok(format!("on train tip {tip}{without}: {}", why.join(". ")))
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

/// The place of what a member was set aside for. Another visit has another.
fn aside_key(repo: &str, pr: u64, visit: &str) -> Result<String> {
    let visit = crate::attempt::digest(visit.as_bytes());
    let repo = crate::queue::token(repo)?;
    Ok(format!("doc.lander.aside.{repo}.{pr}.{}", &visit[..24]))
}

/// Use exact paths or component names only. A test's source field can
/// point to a report artifact, so never infer ownership from that field.
fn owner(paths: &[BTreeSet<String>], work: &Value) -> Option<usize> {
    let failed = work["steps"].as_array()?;
    let mut owners = BTreeSet::new();
    for row in failed.iter().filter(|step| step["status"] == "fail") {
        let name = row["name"].as_str()?;
        let mut touched = paths.iter().enumerate().filter(|(_, member)| {
            member.iter().any(|path| {
                let mut parts = path.split('/');
                matches!(parts.next(), Some("units" | "crates")) && parts.next() == Some(name)
            })
        });
        if let Some((i, _)) = touched.next()
            && touched.next().is_none()
        {
            owners.insert(i);
            continue;
        }
        // A shared step needs a complete, located list. Summaries can
        // truncate failures or report cases without a file.
        let tests = work["tests"]["failures"].as_array()?;
        if work["tests"]["failed"].as_u64()? != tests.len() as u64
            || tests.iter().any(|case| {
                !failed
                    .iter()
                    .any(|step| step["status"] == "fail" && step["name"] == case["step"])
            })
        {
            return None;
        }
        let mut cases = tests.iter().filter(|t| t["step"] == name).peekable();
        cases.peek()?;
        for test in cases {
            let file = test["name"].as_str()?.split("::").next()?;
            if !file.contains('/') {
                return None;
            }
            let mut hits = paths.iter().enumerate().filter(|(_, m)| m.contains(file));
            owners.insert(hits.next()?.0);
            if hits.next().is_some() {
                return None;
            }
        }
    }
    let only = owners.pop_first()?;
    owners.is_empty().then_some(only)
}

impl Lander {
    /// Why a unit train set this visit aside, if one did.
    pub(super) async fn set_aside_before(
        &self,
        ask: &LandAsk,
        visit: &str,
    ) -> Result<Option<String>> {
        let key = aside_key(&ask.repo, ask.pr, visit)?;
        let Some(doc) = self.hub.doc_get(&key).await? else {
            return Ok(None);
        };
        ensure!(
            doc.value["head"] == ask.head && doc.value["visit"] == visit,
            "{key} is of another head"
        );
        let why = doc.value["why"].as_str();
        Ok(Some(
            why.with_context(|| format!("{key} has no reason"))?.into(),
        ))
    }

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
        let Probe {
            failures,
            unavailable,
            passes,
        } = probe;
        let first = candidates.first().context("empty train")?.ask;
        let repo = &first.repo;
        let enabled = || {
            if train.live {
                self.check_train_figures(s, repo)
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
            .map(|f| &f.platform)
            .or_else(|| unavailable.first().map(|(platform, _)| platform))
            .filter(|_| s.gate.stop_on_failure)
            .map(|platform| format!("ended: the gate failed on {platform}"));
        let stop = reason
            .as_deref()
            .map(|why| (why, seconds(s.figures.ask_seconds)));
        let h = self.hub.as_ref();
        enabled()?;
        let settled = self
            .cancellations
            .train_ended(h, repo, gate, &jobs, &replies, stop)
            .await?;
        // The decision retires these requests, and nothing says later what they cost.
        let replies = self.mended(s, r, repo, gate).await?;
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
        if failures.is_empty()
            && let Some((_, reason)) = unavailable.first()
        {
            // The routing ask owns the request. Renew only that entry.
            let ask = candidates[gate.width() - 1].ask;
            let end = End {
                failure: "build_not_run",
                kind: "BLOCKED",
            };
            let mut body = refused(ask, end, &reason.to_string(), Some(main));
            let ids: Vec<_> = unavailable
                .iter()
                .filter_map(|(_, why)| why.missing_id())
                .collect();
            if !ids.is_empty() {
                body["ids"] = json!(ids);
            }
            ensure!(
                schema::accepts("evt.lander.refused.v1", &body),
                "invalid train refusal"
            );
            self.train_tail(candidates, through).await?;
            enabled()?;
            journal.narrow_train(gate, Err((ask, body, None))).await?;
            return Ok(true);
        }

        let mut named = None;
        let failures = searched(gate, failures);
        let search = if let Some(failure) = failures.first() {
            let paths = &train.paths[..gate.width()];
            let good = gate.search.as_ref().map_or(0, |search| search.good);
            let mut owners = BTreeSet::new();
            if !gate.unit_train() {
                for f in &failures {
                    owners.insert(owner(paths, &f.evidence(h).await?));
                }
            }
            if owners.len() == 1 {
                named = owners.pop_first().flatten().filter(|i| *i >= good);
            }
            Search {
                good,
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
            enabled()?;
            journal.restart_train(gate).await?;
            return Ok(true);
        }
        self.train_tail(candidates, through).await?;
        let alone = (search.good + 1 == search.bad).then_some(search.good);
        let decision = match named.or(alone) {
            Some(index) => {
                let Candidate { ask, answered, .. } = &candidates[index];
                let failed: Vec<_> = std::iter::once(&search.failure)
                    .chain(&search.siblings)
                    .collect();
                let why = blame(h, gate, &search, index, &failed).await?;
                // It follows from the decision, which alone is fenced.
                let aside = match gate.unit_train() {
                    true => Some(SetAside {
                        key: aside_key(repo, ask.pr, &answered.visit)?,
                        row: json!({
                            "repo":repo, "pr":ask.pr, "head":ask.head,
                            "visit":answered.visit, "why":crate::standing::line(&why)
                        }),
                    }),
                    false => None,
                };
                Err((*ask, refused(ask, FAILED, &why, Some(main)), aside))
            }
            None if gate.unit_train() => {
                // Those of other units say nothing of a lower tip.
                let siblings = Vec::new();
                Ok(Search { siblings, ..search })
            }
            None => Ok(search),
        };
        enabled()?;
        journal.narrow_train(gate, decision).await?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::train::formation::tests::gated;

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

    #[test]
    fn another_visit_of_a_pull_request_has_another_place() -> Result<()> {
        let of = |repo: &str, pr, visit: &str| aside_key(repo, pr, visit);
        let first = of("demo", 7, "visit-1")?;
        assert!(first.starts_with("doc.lander.aside."), "{first}");
        assert_eq!(first, of("demo", 7, "visit-1")?);
        for other in [
            of("demo", 7, "visit-2")?,
            of("demo", 8, "visit-1")?,
            of("next", 7, "visit-1")?,
        ] {
            assert_ne!(first, other);
        }
        Ok(())
    }

    #[test]
    fn ambiguous_steps_and_shared_paths_do_not_name_a_member() {
        let paths = [
            ["crates/check/src/a.rs", "tests/shared.rs"],
            ["crates/check/src/b.rs", "tests/shared.rs"],
            ["units/checks/src/a.rs", "tests/other.rs"],
        ]
        .map(|pair| BTreeSet::from(pair.map(String::from)));
        let failed = |name: &str| json!({"name":name,"status":"fail"});
        let mut run = json!({"steps":[failed("check")]});
        assert_eq!(owner(&paths, &run), None);
        run["steps"] = json!([failed("checks")]);
        assert_eq!(owner(&paths, &run), Some(2));
        run["steps"] = json!([failed("checks"), failed("other")]);
        assert_eq!(owner(&paths, &run), None);
        run["steps"] = json!([failed("test")]);
        let case = |name: &str| json!({"step":"test","name":name,"source":"tests/other.rs"});
        for (names, expected) in [
            (vec![case("tests/shared.rs::first")], None),
            (vec![case("tests/other.rs::case")], Some(2)),
            (vec![case("case")], None),
            (
                vec![case("tests/other.rs::one"), json!({"name":"two"})],
                None,
            ),
            (vec![case("tests/other.rs::one"), case("mod::two")], None),
            (vec![case("tests/other.rs"), case("tests/unknown.rs")], None),
            (
                vec![case("tests/other.rs"), case("crates/check/src/b.rs")],
                None,
            ),
        ] {
            run["tests"] = json!({"failed":names.len(),"failures":names});
            assert_eq!(owner(&paths, &run), expected);
            run["tests"]["failed"] = json!(names.len() + 1);
            assert_eq!(owner(&paths, &run), None);
        }
    }
}
