//! Repository gates bind work records. Flow marks also cite their events.
//! Only runs that are not producers may establish platform coverage.
use super::*;
use crate::receiver::train::{plan::ReleaseGate, scope::RepositoryGate};
use hgl_ai_kit::hub::{Envelope, is_head};
use std::collections::BTreeSet;

type Records = BTreeMap<String, Value>;

fn object_id(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|s| is_head(s) && s.bytes().any(|b| b != b'0'))
}

fn rows<'a>(doc: &'a Value, key: &str) -> &'a [Value] {
    doc[key].as_array().map_or(&[], Vec::as_slice)
}

pub(super) fn test_plan(build: &Value) -> &Value {
    if kept::compile(build) {
        &build["gate"]["request"]["body"]["plan"]
    } else {
        &build["test_plan"]
    }
}

fn by_path(build: &Value) -> bool {
    rows(build, "steps")
        .iter()
        .chain(test_plan(build).as_array().into_iter().flatten())
        .any(|row| row["selection"] == "unrelated")
}

fn release_work(rule: &ReleaseGate<'_>, build: &Value, run: &Value, base: &str) -> Result<()> {
    match rule {
        ReleaseGate::None => {}
        ReleaseGate::Ordinary => {
            // Without the staged comparison the builder may have selected
            // nightly and left out a required pull-request step.
            let mismatch = rows(build, "steps")
                .iter()
                .chain(test_plan(build).as_array().into_iter().flatten())
                .any(|row| row["trigger_skip"] == "trigger-mismatch");
            ensure!(
                !mismatch || build["compared"] == base,
                "unproved trigger comparison"
            );
        }
        ReleaseGate::Cut(names) => {
            let plan = test_plan(build)
                .as_array()
                .context("missing release plan")?;
            for &name in names {
                ensure!(
                    plan.iter().any(|row| row["name"] == name)
                        && rows(run, "steps")
                            .iter()
                            .any(|r| r["name"] == name && r["status"] == "pass"),
                    "required release step did not pass"
                );
            }
        }
    }
    Ok(())
}

fn tested(run: &Value, build: &Value) -> Result<()> {
    ensure!(
        run["build"] == build["id"]
            && same(run, build, &["purpose", "head", "base_sha"])
            && (run["builder"].is_null() || run["builder"] == build["host"]),
        "wrong repository artifact"
    );
    if run["purpose"] == "ready" {
        let event = &run["asked"]["event"];
        let keys = &["notify", "notify_parts"];
        ensure!(
            event["ask"] == build["asked"]["request"]["env"]["id"]
                && same(event, build, keys)
                && (no_seat(run) || same(run, build, keys)),
            "wrong Ready test target"
        );
    }
    if kept::compile(build) {
        kept::admission(build, run)?;
    }
    ensure!(
        run["test_plan"].is_null() || run["test_plan"] == *test_plan(build),
        "wrong repository test plan"
    );
    plan_agrees(run, build)
}

fn plan_agrees(run: &Value, build: &Value) -> Result<()> {
    let plan = test_plan(build).as_array();
    let ran = rows(run, "steps");
    let omitted = plan.is_some_and(|p| p.iter().any(|row| !row["selection"].is_null()));
    ensure!(
        run["full"] == !omitted,
        "wrong repository test plan or full flag"
    );
    let mut results = BTreeMap::new();
    for step in ran {
        let name = step["name"].as_str().context("missing result name")?;
        ensure!(
            results.insert(name, step).is_none(),
            "duplicate test result"
        );
    }
    if let Some(plan) = plan {
        for row in plan {
            let name = row["name"].as_str().context("missing test name")?;
            let result = results.remove(name).context("missing planned test")?;
            let runs = row["selection"].is_null() && row["trigger_skip"].is_null();
            ensure!(
                same(row, result, &["selection", "trigger_skip", "left_for"])
                    && result["status"] == if runs { "pass" } else { "skipped" },
                "test result differs from plan"
            );
        }
        ensure!(results.is_empty(), "unexpected test result");
    } else {
        ensure!(
            ran.iter().all(|r| r["status"] == "pass"),
            "unplanned test skip"
        );
    }
    Ok(())
}

pub(super) fn ready_request(doc: &Value) -> Result<()> {
    let request = &doc["asked"]["request"];
    let env = &request["env"];
    let job = &request["body"];
    let about = &env["about"];
    let stamp: Envelope = serde_json::from_value(env.clone())
        .ok()
        .context("invalid Ready envelope")?;
    ensure!(
        stamp.check().is_ok()
            && stamp.sender.strip_prefix("bridge.").is_some_and(is_host)
            && stamp.role.is_some()
            && stamp.kind == "req.builder.run"
            && stamp.v == 2
            && about["repo"] == job["repo"]
            && about["issue"] == job["issue"]
            && about.get("head").is_none_or(|h| h == &job["head"])
            && job.get("notify_parts").is_none()
            && same(job, doc, &["repo", "unit", "purpose", "head"])
            && ["platform", "arch", "host"]
                .iter()
                .all(|k| job.get(*k).is_none_or(|v| v == &doc[*k])),
        "wrong Ready request"
    );
    if let Some(hgl_ai_kit::hub::Seat::Worker { role, .. }) = stamp.from_seat() {
        let expected = match role.as_str() {
            "impl" => "implementor",
            "debug" => "debugger",
            "test" => "test-writer",
            "pin" => "pin-updater",
            "review" => "reviewer",
            s if s.starts_with("review-") => "reviewer",
            _ => anyhow::bail!("unknown Ready role"),
        };
        ensure!(
            stamp.role.as_deref() == Some(expected) && (role == "pin" || stamp.account.is_some()),
            "wrong Ready role"
        );
    }
    if let Some(name) = stamp.seat {
        ensure!(
            doc["notify"] == name
                && doc.get("notify_parts").is_none()
                && job.get("notify").is_none_or(|v| v == &name),
            "wrong control target"
        );
    } else {
        let parts = &env["seat_parts"];
        ensure!(
            stamp.seat_parts.is_some()
                && same(parts, job, &["repo", "issue"])
                && doc["notify_parts"] == *parts
                && doc.get("notify").is_none()
                && job.get("notify").is_none(),
            "wrong worker target"
        );
    }
    Ok(())
}

fn lookup<'a>(records: &'a Records, key: &Value) -> Result<&'a Value> {
    records
        .get(key.as_str().context("missing work ID")?)
        .context("missing bound work")
}

fn original<'a>(records: &'a Records, row: &'a Value) -> Result<&'a Value> {
    let Some(reuse) = row.get("reused") else {
        return Ok(row);
    };
    let maker = lookup(records, &reuse["from"])?;
    ensure!(
        maker.get("reused").is_none()
            && maker["host"] == reuse["host"]
            && steps(row).eq(steps(maker))
            && same(
                row,
                maker,
                &["recipe_rev", "full", "kind", "packed", "tests", "tree"]
            ),
        "different repository work under reuse"
    );
    Ok(maker)
}

impl<S: Source> Proof<'_, S> {
    fn repository_record(
        &self,
        pass: &Pass,
        kind: Kind,
        row: &Value,
        producer: bool,
    ) -> Result<()> {
        ensure!(
            object_id(&row["head"])
                && ["base_sha", "checkout_sha", "source_head"]
                    .iter()
                    .all(|k| row.get(*k).is_none_or(object_id))
                && rows(row, "steps")
                    .iter()
                    .chain(rows(row, "test_plan"))
                    .all(|s| s.get("left_for").is_none()),
            "invalid repository work or deferred step"
        );
        if kind == Build {
            let job = &row["asked"]["request"]["body"];
            ensure!(
                job.get("steps").is_none()
                    && job
                        .get("test")
                        .is_none_or(|t| t["release"] == true && absent(t, &["steps", "times"]))
                    && (row["test_plan"].is_array()
                        || rows(row, "steps").iter().any(|r| r["status"] == "pass")),
                "incomplete repository build"
            );
        }
        if producer {
            ensure!(
                row["purpose"] == "ready"
                    || (row["purpose"] == "gate" && no_seat(row) && object_id(&row["base_sha"])),
                "invalid repository producer"
            );
            self.complete(pass, kind, row)?;
            self.scope(pass, kind, row, true)
        } else {
            self.statement(pass, kind, row)
        }
    }

    pub(super) async fn repository(&self, gate: &RepositoryGate) -> Result<()> {
        self.repository_cited(gate, None, || anyhow::bail!("missing kept gate events"))
            .await
    }

    pub(super) async fn repository_cited(
        &self,
        gate: &RepositoryGate,
        mut places: Option<BTreeMap<(String, String), u64>>,
        full_plan: impl FnOnce() -> Result<Plans>,
    ) -> Result<()> {
        let required = &gate.platforms;
        let mut builds = Records::new();
        let mut runs = Records::new();
        for (kind, records) in [(Build, &mut builds), (Run, &mut runs)] {
            let (stream, prefix, _) = kind.record();
            for bound in self.target.bounds.iter().filter(|b| b.stream == stream) {
                if let Some(id) = bound.subject.strip_prefix(prefix) {
                    let doc = self.document(kind, &Value::from(id)).await?;
                    records.insert(id.into(), doc);
                }
            }
        }
        let plans = if builds.values().any(kept::compile) {
            Some(full_plan()?)
        } else {
            None
        };
        let producers: BTreeSet<_> = runs
            .values()
            .filter_map(|r| r["reused"]["from"].as_str())
            .collect();
        let mut used_runs = BTreeSet::new();
        let mut used_builds = BTreeSet::new();
        let mut covered = BTreeSet::new();
        for (id, run) in &runs {
            if producers.contains(id.as_str()) {
                continue;
            }
            let os = run["platform"].as_str().context("missing platform")?;
            let arch = match run["arch"].as_str().context("missing architecture")? {
                "aarch64" => "arm64",
                arch => arch,
            };
            let pass = Pass {
                unit: "repository".into(),
                platform: format!("{os}-{arch}"),
                build: 0,
                verdict: 0,
            };
            ensure!(
                required.contains(&pass.platform),
                "unexpected gate platform"
            );
            let build = lookup(&builds, &run["build"])?;
            if kept::compile(build) {
                ensure!(places.is_some(), "missing kept gate events");
                plans.as_ref().context("missing repository plan")?.check(
                    &pass,
                    Run,
                    run,
                    self.target.base,
                )?;
            }
            if let Some(at) = &mut places {
                let mut take = |kind: Kind, row: &Value| {
                    at.remove(&(
                        kind.event().1.to_owned(),
                        row["id"].as_str().context("missing gate id")?.to_owned(),
                    ))
                    .context("missing tested event")
                };
                let first = take(Build, build)?;
                let last = take(Run, run)?;
                ensure!(first < last, "unordered tested events");
                let built = self.event(&pass, Build, first).await?;
                let tested = self.event(&pass, Run, last).await?;
                self.agree(&built, &tested, build, run)?;
            }
            self.repository_record(&pass, Run, run, false)?;
            self.repository_record(&pass, Build, build, false)?;
            tested(run, build)?;
            let maker = original(&builds, build)?;
            let actual = original(&runs, run)?;
            let prior = lookup(&builds, &actual["build"])?;
            ensure!(
                original(&builds, prior)?["id"] == maker["id"],
                "different artifact tested"
            );
            if actual["id"] != run["id"] {
                self.repository_record(&pass, Run, actual, true)?;
                ensure!(
                    prior["id"] != build["id"]
                        || actual["asked"]["event"]["id"] == run["asked"]["event"]["id"],
                    "wrong original build event"
                );
                tested(actual, prior)?;
            }
            let release = gate.root.release_for(&pass.platform)?;
            let chain = [build, maker, prior];
            let omitted = chain.iter().any(|b| by_path(b));
            ensure!(
                !omitted || !gate.recipes_changed,
                "path omission across a recipe change"
            );
            let compare = self.target.train || omitted;
            for (index, &b) in chain.iter().enumerate() {
                if chain[..index].iter().any(|other| other["id"] == b["id"]) {
                    continue;
                }
                if b["id"] != build["id"] {
                    self.repository_record(&pass, Build, b, true)?;
                }
                ensure!(
                    !compare || b["compared"] == self.target.base,
                    "wrong comparison base"
                );
                ensure!(
                    !self.target.train
                        || b["purpose"] == "ready"
                        || b["base_sha"] == self.target.base,
                    "wrong train base"
                );
                if kept::compile(b) {
                    plans.as_ref().context("missing repository plan")?.check(
                        &pass,
                        Build,
                        b,
                        self.target.base,
                    )?;
                    // A pack producer with no run has no test plan. The
                    // cited admission already covers the release cut.
                    if b.get("gate").is_none() {
                        used_builds.insert(b["id"].as_str().context("missing build ID")?);
                        continue;
                    }
                }
                if b["id"] != build["id"] && b["id"] != prior["id"] {
                    plan_agrees(actual, b)?;
                }
                release_work(&release, b, actual, self.target.base)?;
                used_builds.insert(b["id"].as_str().context("missing build ID")?);
            }
            used_runs.insert(id.as_str());
            used_runs.insert(actual["id"].as_str().context("missing run ID")?);
            covered.insert(pass.platform);
        }
        ensure!(
            places.is_none_or(|p| p.is_empty())
                && !covered.is_empty()
                && &covered == required
                && used_runs.len() == runs.len()
                && used_builds.len() == builds.len(),
            "incomplete repository work"
        );
        Ok(())
    }
}
