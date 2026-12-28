//! A diagnostic prefix is never landed. Keep the original order, halve
//! the unresolved interval and regate the survivors as one group.
//!
//! Of a unit train only the members that touch the failed unit are suspects, and a probe
//! builds that unit on that platform alone. The search ends at the first member with which
//! the stack is red, so a fault that needs two of them is of the later one.
use super::*;
use crate::journal::Search;

pub(super) const FAILED: End = End {
    failure: "build_failed",
    kind: "BLOCKED",
};

/// The members of a unit train that a failure leaves no choice about, each with what
/// failed. `search`: its bounds, and every failure at the upper one.
fn alone<'a>(gate: &TrainGate, search: &'a Search) -> BTreeMap<usize, Vec<&'a plan::TrainFailure>> {
    let mut found = BTreeMap::<_, Vec<_>>::new();
    for failure in std::iter::once(&search.failure).chain(&search.siblings) {
        let unit = failure.unit.as_deref().unwrap_or(plan::REPOSITORY);
        if let [only] = gate.suspects(unit, search.good, search.bad)[..] {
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
    // Without units each member is a suspect, and none has a target.
    let suspects = |good, bad| match &search.failure.unit {
        Some(unit) => gate.suspects(unit, good, bad),
        None => (good..bad).collect(),
    };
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
            journal.narrow_train(gate, Err((ask, body))).await?;
            return Ok(true);
        }

        let mut named = None;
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
            let mut full = gate.clone();
            full.restart();
            enabled()?;
            journal
                .save_train(journal.train().to_vec(), Some(full))
                .await?;
            return Ok(true);
        }
        self.train_tail(candidates, through).await?;
        let decision = if gate.unit_train() {
            let mut first = None;
            for (index, failed) in alone(gate, &search) {
                let why = blame(h, gate, &search, index, &failed).await?;
                let Candidate { ask, answered, .. } = &candidates[index];
                let key = aside_key(repo, ask.pr, &answered.visit)?;
                let row = json!({
                    "repo":repo, "pr":ask.pr, "head":ask.head, "visit":answered.visit,
                    "why":crate::redact::redact(&why)
                });
                enabled()?;
                // Saved first: from here on this visit only ends, whoever holds the lease.
                // One that is there already says why.
                match h.doc_create(&key, row).await {
                    Ok(_) | Err(HubError::Conflict { .. }) => {}
                    Err(e) => return Err(e.into()),
                }
                first.get_or_insert((*ask, refused(ask, FAILED, &why, Some(main))));
            }
            // The others that are set aside end at the next look.
            first.map_or_else(
                || {
                    let siblings = Vec::new();
                    Ok(Search { siblings, ..search })
                },
                Err,
            )
        } else {
            let culprit = named.or_else(|| (search.good + 1 == search.bad).then_some(search.good));
            match culprit {
                Some(index) => {
                    let ask = candidates[index].ask;
                    let failed: Vec<_> = std::iter::once(&search.failure)
                        .chain(&search.siblings)
                        .collect();
                    let why = blame(h, gate, &search, index, &failed).await?;
                    Err((ask, refused(ask, FAILED, &why, Some(main))))
                }
                None => Ok(search),
            }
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
