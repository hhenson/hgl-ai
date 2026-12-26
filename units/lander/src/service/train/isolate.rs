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
        let mut files = BTreeSet::new();
        if let Some(tests) = work["tests"]["failures"].as_array() {
            for test in tests.iter().filter(|t| t["step"] == name) {
                let file = test["name"].as_str()?.split("::").next()?;
                if file.contains('/') {
                    files.insert(file);
                }
            }
        }
        if files.is_empty() {
            let touches = |path: &String| {
                let mut parts = path.split('/');
                matches!(parts.next(), Some("units" | "crates")) && parts.next() == Some(name)
            };
            let mut hits = paths
                .iter()
                .enumerate()
                .filter(|(_, member)| member.iter().any(touches));
            owners.insert(hits.next()?.0);
            if hits.next().is_some() {
                return None;
            }
        } else {
            for file in files {
                let mut hits = paths
                    .iter()
                    .enumerate()
                    .filter(|(_, member)| member.contains(file));
                owners.insert(hits.next()?.0);
                if hits.next().is_some() {
                    return None;
                }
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
        failures: Vec<plan::TrainFailure>,
    ) -> Result<bool> {
        let first = candidates.first().context("empty train")?.ask;
        let repo = &first.repo;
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
        if !self
            .cancellations
            .train_ended(h, repo, gate, &jobs, &replies, stop)
            .await?
        {
            train.isolating =
                Some("waiting for the other train jobs before isolating the failure".into());
            return Ok(false);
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
            }
        } else {
            let mut search = gate.search.clone().context("no failing upper bound")?;
            search.good = gate.width();
            search
        };
        let main = &gate.members[0].staged.main;
        ensure!(
            remote.ws.remote_ref(&remote.forge, MAIN).await?.as_ref() == Some(main),
            "main moved during train isolation"
        );
        self.same_evt().await?;
        let mut slot = r.slot.lock().await;
        let journal = self.journal(&mut slot, repo, &s.figures).await?;
        journal.refresh().await?;
        ensure!(
            journal.lease_token() == lease
                && journal.train_jobs() == &jobs
                && journal.train_answers() == &replies
                && candidates
                    .iter()
                    .all(|c| journal.queue().asks().contains(c.ask)),
            "train changed during isolation"
        );
        search.failure.evidence(h).await?;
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
            (vec![case("tests/other.rs"), case("tests/unknown.rs")], None),
            (
                vec![case("tests/other.rs"), case("crates/check/src/b.rs")],
                None,
            ),
        ] {
            run["tests"] = json!({"failures":names});
            assert_eq!(owner(&paths, &run), expected);
        }
    }
}
