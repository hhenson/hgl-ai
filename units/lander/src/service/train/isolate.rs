//! A diagnostic prefix is never landed. Keep the original order, halve
//! the unresolved interval and regate the survivors as one group.
use super::*;
use crate::journal::Search;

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
            for f in &failures {
                owners.insert(owner(paths, &f.evidence(h).await?));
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
        let culprit = named.or_else(|| (search.good + 1 == search.bad).then_some(search.good));
        let decision = if let Some(index) = culprit {
            let ask = candidates[index].ask;
            let end = End {
                failure: "build_failed",
                kind: "BLOCKED",
            };
            let why = format!(
                "{} on train tip {}",
                search.failure,
                gate.members[search.bad - 1].staged.merge
            );
            Err((ask, refused(ask, end, &why, Some(main))))
        } else {
            Ok(search)
        };
        enabled()?;
        journal.narrow_train(gate, decision).await?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
