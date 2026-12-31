//! Interrupt work at the host that owns it. The durable stop goes first:
//! after a builder wins the race and publishes a pass, even a tester
//! that has not seen the event yet will find the reason before starting.
use super::*;
use crate::journal::{SentGate, TrainGate, TrainJobs};

#[derive(Default)]
pub(super) struct Work {
    builds: tokio::sync::OnceCell<hub::Held>,
    runs: tokio::sync::OnceCell<hub::Held>,
}

fn pending(r: &Value) -> bool {
    matches!(r["status"].as_str(), Some("queued" | "running"))
}

// A manual fresh or again keeps the original request but has a new ID.
// Never follow reuse back to a producer, which may serve other gates.
fn automatic(b: &Value) -> bool {
    let request = &b["asked"]["request"];
    let env = &request["env"];
    let body = &request["body"];
    env["kind"] == "req.builder.run"
        && b["replaces"].is_null()
        && b["retry_of"].is_null()
        && (b["id"] == body["id"] || b["automatic_retry"] == true)
        && ["repo", "head", "purpose"]
            .iter()
            .all(|k| b[k].is_string() && b[k] == body[k])
        && match b["purpose"].as_str() {
            Some("gate") => env["sender"] == "lander",
            Some("ready") => {
                env["sender"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("bridge."))
                    && env["role"] != "operator"
            }
            _ => false,
        }
}

/// Coordinator repeats preserve the request. Manual replacements can copy it too.
pub(super) fn train_retry<'a>(
    b: &'a Value,
    repo: &str,
    gate: &TrainGate,
    jobs: &TrainJobs,
) -> Option<&'a str> {
    if b["automatic_retry"] != true || !automatic(b) {
        return None;
    }
    let id = b["asked"]["request"]["env"]["id"].as_str()?;
    let job = jobs.get(id)?;
    let base = &gate.members[0].staged.main;
    (b["id"] != job.build
        && plan::owns_gate(
            b,
            repo,
            &gate.tip().merge,
            base,
            job.target(),
            &job.build,
            id,
        ))
    .then_some(id)
}

/// Whether this build answers a request of these jobs, also as a repeat of it.
fn gate_owns(b: &Value, repo: &str, gate: &TrainGate, jobs: &TrainJobs) -> bool {
    let tip = &gate.tip().merge;
    let base = &gate.members[0].staged.main;
    let Some(id) = b["asked"]["request"]["env"]["id"].as_str() else {
        return false;
    };
    jobs.get(id)
        .is_some_and(|job| plan::owns_gate(b, repo, tip, base, job.target(), &job.build, id))
}

pub(super) async fn interrupt(
    h: &dyn Hub,
    unit: &str,
    r: &Value,
    reason: &str,
    until: Time,
) -> Result<()> {
    let id = r["id"].as_str().context("missing work id")?;
    let host = r["host"].as_str().context("missing work host")?;
    let kind = format!("req.{unit}.cancel");
    let body = json!({"id":id,"reason":reason});
    ensure!(
        schema::accepts(&format!("{kind}.v1"), &body),
        "invalid cancellation"
    );
    let request = hub::new_id();
    let draft = Draft::new(kind, body).id(&request).host(host);
    let Answer::Reply(m) = h.request(draft, until).await? else {
        anyhow::bail!("no answer to cancellation of {id}");
    };
    let (_, reply) = Reply::of(&m.body)
        .filter(|(of, _)| of == &request && is_service(&m.env.sender, unit))
        .context("invalid reply to cancellation")?;
    ensure!(
        reply.state != Said::Refused,
        "{unit} refused cancellation of {id}"
    );
    Ok(())
}

pub(super) async fn is_stopped(h: &dyn Hub, id: &str) -> Result<bool> {
    let stop = h.doc_get(&format!("doc.lander.cancel.{id}")).await?;
    Ok(stop.is_some())
}

pub(super) async fn mark(h: &dyn Hub, id: &str, reason: &str) -> Result<String> {
    let key = format!("doc.lander.cancel.{id}");
    let body = json!({"id":id,"reason":reason});
    ensure!(
        schema::accepts("doc.lander.cancel.v1", &body),
        "invalid stop"
    );
    let why = match h.doc_create(&key, body).await {
        Ok(_) => reason.to_owned(),
        Err(HubError::Conflict { .. }) => {
            let old = h.doc_get(&key).await?.context("missing stop")?;
            ensure!(
                old.value["id"] == id && schema::accepts("doc.lander.cancel.v1", &old.value),
                "wrong stop"
            );
            old.value["reason"].as_str().unwrap().to_owned()
        }
        Err(e) => return Err(e.into()),
    };
    Ok(why)
}

impl Work {
    /// Every build that the hub has. After the first call only what was written since is read.
    pub(super) async fn builds(&self, h: &dyn Hub) -> Result<hub::HeldDocs> {
        let hold = || h.doc_hold("doc.builder.build.");
        Ok(self.builds.get_or_try_init(hold).await?.newest().await?)
    }

    /// The recorded builds of this ask, without a listing of the bucket for each ask.
    pub(super) async fn recorded_for(
        &self,
        h: &dyn Hub,
        ask: &LandAsk,
    ) -> Result<BTreeSet<String>> {
        Ok(plan::recorded_in(&*self.builds(h).await?, ask))
    }

    /// AskedOn remembers bases, including expired and completed ones. Check
    /// the physical gates instead, including retries and the gap between a
    /// build passing and the tester taking its release run.
    pub(super) async fn gate_wait(&self, h: &dyn Hub, repo: &str) -> Result<Option<String>> {
        let mut running = BTreeSet::new();
        let builds = self.builds(h).await?;
        let mut tests = BTreeSet::new();
        for doc in builds.values() {
            let b = &doc.value;
            let req = &b["asked"]["request"];
            if req["body"]["compile_only"]["keep"].is_object()
                || req["env"]["sender"] != "lander"
                || req["env"]["kind"] != "req.builder.run"
                || req["body"]["repo"] != repo
                || req["body"]["purpose"] != "gate"
                || !b["replaces"].is_null()
                || (b["automatic_retry"] != true
                    && (!b["retry_of"].is_null() || b["id"] != req["body"]["id"]))
            {
                continue;
            }
            if pending(b) {
                running.insert(b["id"].as_str().context("missing gate build id")?);
            }
            if b["status"] == "pass" && b["test"].is_object() {
                tests.insert(b["id"].as_str().context("missing gate build id")?);
            }
        }
        let runs = self
            .runs
            .get_or_try_init(|| h.doc_hold("doc.tester.run."))
            .await?
            .newest()
            .await?;
        for doc in runs.values() {
            let r = &doc.value;
            if r["repo"] == repo && r["purpose"] == "gate" && plan::automatic_release(r) {
                if pending(r) {
                    running.insert(r["build"].as_str().context("missing test build id")?);
                }
                if let Some(id) = r["build"].as_str() {
                    tests.remove(id);
                }
            }
        }
        let mut reasons = Vec::new();
        for (what, ids) in [
            ("no automatic test claimed", tests),
            ("queued or running", running),
        ] {
            if !ids.is_empty() {
                reasons.push(format!(
                    "{what} for {}",
                    ids.into_iter().collect::<Vec<_>>().join(", ")
                ));
            }
        }
        Ok((!reasons.is_empty()).then(|| {
            format!(
                "waiting for individual gates to finish, {}",
                reasons.join("; ")
            )
        }))
    }

    /// A changed base or policy invalidates a decision, but leaves its
    /// running gate alone. A withdrawal or failure can stop its own work.
    /// In both cases wait for the build *and* its automatic release test.
    pub(super) async fn train_ended(
        &self,
        h: &dyn Hub,
        repo: &str,
        gate: &TrainGate,
        jobs: &TrainJobs,
        answers: &plan::Asked,
        stop: Option<(&str, chrono::Duration)>,
    ) -> Result<Option<BTreeSet<String>>> {
        let tip = &gate.tip().merge;
        let base = &gate.members[0].staged.main;
        ensure!(
            answers.keys().all(|id| jobs.contains_key(id)),
            "missing train request record"
        );
        gate.check_jobs(jobs)?;
        let owns = |b: &Value| gate_owns(b, repo, gate, jobs);
        let builds = self.builds(h).await?;
        let mut tests = BTreeSet::new();
        let mut pending = false;
        // Documents can precede the events. Return every failed ID so
        // isolation cannot attribute the gate from only the first event.
        let mut failed_builds = BTreeSet::new();
        let mut observe = |b: &Value| -> Result<bool> {
            Ok(match b["status"].as_str() {
                Some("fail") => {
                    failed_builds
                        .insert(b["id"].as_str().context("missing failed build")?.to_owned());
                    false
                }
                Some("stopped" | "not-run") => false,
                Some("pass") => {
                    if b["test"].is_object() {
                        tests.insert(b["id"].as_str().context("missing build id")?.to_owned());
                    }
                    false
                }
                _ => true,
            })
        };
        for (id, job) in jobs {
            let reply = answers.get(id).map(|(_, told)| told);
            let key = format!("doc.builder.build.{}", job.build);
            let doc = builds.get(&key);
            let Some(b) = doc.map(|d| &d.value).filter(|b| {
                owns(b) && b["id"] == job.build && b["asked"]["request"]["env"]["id"] == *id
            }) else {
                // IdTaken leaves a foreign record. Never stop that build. The record says
                // the same as the refusal, where that was lost (#6588).
                let taken = || {
                    doc.is_some_and(|d| {
                        let owner = d.value["asked"]["request"]["env"]["id"].as_str();
                        foreign(&d.value, &job.build, jobs)
                            || (d.value["id"] == job.build
                                && owner.filter(|owner| *owner != id.as_str()).is_some_and(
                                    |owner| {
                                        jobs.get(owner)
                                            .is_some_and(|other| other.build == job.build)
                                            && owns(&d.value)
                                    },
                                ))
                    })
                };
                if matches!(reply, Some(Told::Late { .. } | Told::Refused { .. }))
                    || reply.is_none() && taken()
                {
                    continue;
                }
                ensure!(
                    doc.is_none(),
                    "another request owns train build {}",
                    job.build
                );
                // A save before the send can outlive the sender. Do not
                // abandon an accepted request merely because a read failed.
                if reply.is_some() || h.clock().now() < job.until {
                    pending = true;
                } else {
                    // Fence a late admission after an ambiguous send. A
                    // builder that recorded work concurrently must finish.
                    mark(h, &job.build, &format!("ended: replaced by {base}")).await?;
                    pending |= h.doc_get(&key).await?.is_some();
                }
                continue;
            };
            pending |= observe(b)?;
            if let Some((reason, _)) = stop {
                mark(h, &job.build, reason).await?;
            }
        }
        // A coordinator retry has a different build ID, but keeps the
        // original request. Manual reruns and shared producers are separate.
        for (name, doc) in builds.iter() {
            let b = &doc.value;
            if train_retry(b, repo, gate, jobs).is_some() {
                ensure!(
                    name.strip_prefix("doc.builder.build.") == b["id"].as_str(),
                    "wrong train retry ID"
                );
                pending |= observe(b)?;
            }
        }
        if let Some((reason, wait)) = stop {
            self.stop(h, reason, owns, wait).await?;
        }
        // Drain even superseded physical jobs. Only failures the gate
        // still judges (including their producers) can name a culprit.
        let mut failed = BTreeSet::new();
        for id in failed_builds {
            if !plan::build_replaced(h, &id).await? {
                failed.insert(id);
            }
        }
        if tests.is_empty() {
            return Ok((!pending).then_some(failed));
        }
        let runs = self
            .runs
            .get_or_try_init(|| h.doc_hold("doc.tester.run."))
            .await?
            .newest()
            .await?;
        let mut finished = BTreeSet::new();
        for (name, doc) in runs.iter() {
            let r = &doc.value;
            let Some(build) = r["build"].as_str().filter(|b| tests.contains(*b)) else {
                continue;
            };
            if r["repo"] != repo
                || r["head"] != *tip
                || r["purpose"] != "gate"
                || !plan::automatic_release(r)
            {
                continue;
            }
            ensure!(
                name.strip_prefix("doc.tester.run.") == r["id"].as_str(),
                "wrong train run ID"
            );
            match r["status"].as_str() {
                Some("pass" | "fail" | "stopped" | "not-run") => {
                    if r["status"] == "fail" {
                        let id = r["id"].as_str().context("missing failed run")?;
                        if !plan::run_replaced(h, id).await? {
                            failed.insert(id.to_owned());
                        }
                    }
                    finished.insert(build.to_owned());
                }
                _ => pending = true,
            }
        }
        Ok((!pending && tests == finished).then_some(failed))
    }

    /// Stop the work of a search that has no purpose any more. Unlike [Self::train_ended] this
    /// waits for no work and no reply: once this returns, each job has its durable stop, also
    /// one still being admitted, which its host reads by itself. The request to interrupt it
    /// only frees the host earlier.
    pub(super) async fn give_up(
        &self,
        h: &Arc<dyn Hub>,
        repo: &str,
        gate: &TrainGate,
        jobs: &TrainJobs,
        (reason, wait): (&str, chrono::Duration),
    ) -> Result<()> {
        let owns = |b: &Value| gate_owns(b, repo, gate, jobs);
        // Before the scan, so that each is either stopped here or in its snapshot.
        for job in jobs.values() {
            // The ID can be of other work, which goes on.
            let doc = h
                .doc_get(&format!("doc.builder.build.{}", job.build))
                .await?;
            if doc.is_none_or(|doc| owns(&doc.value)) {
                mark(h.as_ref(), &job.build, reason).await?;
            }
        }
        let stops = self.mark_all(h.as_ref(), reason, owns).await?;
        let until = h.clock().now() + wait;
        for (unit, work, why) in stops {
            let h = h.clone();
            tokio::spawn(async move {
                if let Err(e) = interrupt(h.as_ref(), unit, &work, &why, until).await {
                    let id = &work["id"];
                    tracing::warn!(%id, "work given up is not interrupted: {e:#}");
                }
            });
        }
        Ok(())
    }

    // Read each bucket once, then its changes. A gate failure concerns every
    // target, including builds whose replies were lost before a restart.
    async fn stop(
        &self,
        h: &dyn Hub,
        reason: &str,
        matches: impl Fn(&Value) -> bool,
        wait: chrono::Duration,
    ) -> Result<()> {
        let stops = self.mark_all(h, reason, matches).await?;
        let until = h.clock().now() + wait;
        let requests = stops
            .iter()
            .map(|(unit, work, why)| interrupt(h, unit, work, why, until));
        for result in join_all(requests).await {
            result?;
        }
        Ok(())
    }

    /// Write each durable stop. Gives the unit, the record and the reason of what is under way.
    async fn mark_all(
        &self,
        h: &dyn Hub,
        reason: &str,
        matches: impl Fn(&Value) -> bool,
    ) -> Result<Vec<(&'static str, Value, String)>> {
        let builds = self.builds(h).await?;
        let mut stopped = BTreeMap::new();
        for (name, doc) in builds.iter() {
            let b = &doc.value;
            if !(pending(b) || b["status"] == "pass") || !matches(b) || !automatic(b) {
                continue;
            }
            let id = b["id"].as_str().context("missing build id")?;
            ensure!(name == &format!("doc.builder.build.{id}"), "wrong build id");
            let why = mark(h, id, reason).await?;
            stopped.insert(id, (b, why));
        }
        if stopped.is_empty() {
            return Ok(Vec::new());
        }
        // A test queued after this snapshot reads its stop at admission.
        let runs = self
            .runs
            .get_or_try_init(|| h.doc_hold("doc.tester.run."))
            .await?
            .newest()
            .await?;
        let mut under_way = Vec::new();
        for (b, why) in stopped.values() {
            if pending(b) {
                under_way.push(("builder", (*b).clone(), why.clone()));
            }
        }
        for doc in runs.values() {
            let r = &doc.value;
            if pending(r)
                && (r["retry_of"].is_null() || r["automatic_retry"] == true)
                && r["replaces"].is_null()
                && r["asked"]["event"]["kind"] == "evt.builder.built"
                && r["asked"]["event"]["build"] == r["build"]
                && r["asked"]["request"].is_null()
                && let Some((b, why)) = r["build"].as_str().and_then(|id| stopped.get(id))
                && ["repo", "head", "purpose"].iter().all(|k| r[k] == b[k])
            {
                under_way.push(("tester", r.clone(), why.clone()));
            }
        }
        Ok(under_way)
    }

    /// The scans see no build that the builder is still admitting. Stop those by their IDs
    /// before the scan, so that each is either stopped here or in its snapshot.
    async fn stop_unrecorded(
        &self,
        h: &dyn Hub,
        sent: &[SentGate],
        reason: &str,
        matches: impl Fn(&SentGate) -> bool,
    ) -> Result<()> {
        for row in sent.iter().filter(|row| matches(row)) {
            if !plan::recorded(h, &row.build).await? {
                mark(h, &row.build, reason).await?;
            }
        }
        Ok(())
    }

    /// A confirmed stack made these individual gates redundant. Include
    /// automatic retries and sends whose admission reply is still in flight.
    pub(super) async fn covered(
        &self,
        h: &dyn Hub,
        prefix: &[&LandAsk],
        tip: &str,
        sent: &[SentGate],
        wait: chrono::Duration,
    ) -> Result<()> {
        let reason = format!("ended: replaced by {tip}");
        let unrecorded =
            |row: &SentGate| prefix.iter().any(|a| a.pr == row.pr && a.head == row.head);
        self.stop_unrecorded(h, sent, &reason, unrecorded).await?;
        let shorter = |b: &Value| {
            let about = &b["asked"]["request"]["env"]["about"];
            b["purpose"] == "gate"
                && prefix
                    .iter()
                    .any(|a| b["repo"] == a.repo && about["pr"] == a.pr && b["head"] == a.head)
        };
        self.stop(h, &reason, shorter, wait).await
    }

    /// `sent`: the saved requests of the repository.
    pub(super) async fn failed(
        &self,
        h: &dyn Hub,
        (gate, sent): (&plan::Gate<'_>, &[SentGate]),
        platform: &str,
        settings: &Settings,
        stacked: bool,
    ) -> Result<bool> {
        if !settings.gate.stop_on_failure {
            return Ok(false);
        }
        let ask = gate.ask;
        let visit = gate.request_visit();
        // Also those asked for before the ask named this life of the task.
        let sibling = |b: &Value| {
            let request = &b["asked"]["request"];
            b["purpose"] == "gate"
                && b["repo"] == ask.repo
                && b["head"] == ask.head
                && request["env"]["about"]["pr"] == ask.pr
                && plan::of_entry(request, ask, &visit)
                && (!stacked || request["body"]["base"] == gate.staged.main)
        };
        let unrecorded = |row: &SentGate| {
            row.pr == ask.pr
                && row.head == ask.head
                && plan::is_id_of(&row.request, ask, &visit, row.life)
                && (!stacked || row.base == gate.staged.main)
        };
        let reason = format!("ended: the gate failed on {platform}");
        self.stop_unrecorded(h, sent, &reason, unrecorded).await?;
        self.stop(h, &reason, sibling, seconds(settings.figures.ask_seconds))
            .await?;
        Ok(true)
    }

    pub(super) async fn replaced(
        &self,
        h: &dyn Hub,
        repo: &str,
        pr: u64,
        (head, train_tip, sent): (&str, Option<&str>, &[SentGate]),
        facts: &[Message],
        figures: &Figures,
    ) -> Result<()> {
        ensure!(full_head(head), "invalid replacement head");
        let reason = format!("ended: replaced by {head}");
        let unrecorded = |row: &SentGate| row.pr == pr && row.head != head;
        self.stop_unrecorded(h, sent, &reason, unrecorded).await?;
        // Ready requests usually name only the task. Require evidence that
        // their commit actually belonged to this PR. A worker may already be
        // building the next push, which the forge has yet to announce.
        let mut old = BTreeSet::new();
        let mut tasks = BTreeSet::from([pr]);
        for m in facts {
            if m.env.sender == "forge"
                && m.env.kind == "evt.forge.pr"
                && let Some(a) = &m.env.about
                && a.repo.as_deref() == Some(repo)
                && a.pr == Some(pr)
            {
                tasks.extend(a.issue);
                old.extend(a.head.as_deref().filter(|s| *s != head));
            }
        }
        let earlier = |b: &Value| {
            let about = &b["asked"]["request"]["env"]["about"];
            b["repo"] == repo
                && b["head"] != head
                && match b["purpose"].as_str() {
                    Some("gate") => {
                        about["pr"] == pr && !train_tip.is_some_and(|tip| b["head"] == tip)
                    }
                    Some("ready") => {
                        b["head"].as_str().is_some_and(|s| old.contains(s))
                            && about["pr"].as_u64().map_or_else(
                                || about["issue"].as_u64().is_some_and(|n| tasks.contains(&n)),
                                |n| n == pr,
                            )
                    }
                    _ => false,
                }
        };
        self.stop(h, &reason, earlier, seconds(figures.ask_seconds))
            .await
    }
}

/// Whether the builder gave this ID to other work, so that no request of these jobs can run
/// under it. `asked` is in the first write of a record and never changes. One that is not
/// whole proves nothing.
fn foreign(build: &Value, id: &str, jobs: &TrainJobs) -> bool {
    let asked = &build["asked"];
    build["id"] == id
        && schema::build_asked(asked)
        && asked["request"]["env"]["id"]
            .as_str()
            .is_none_or(|request| !jobs.contains_key(request))
}

#[cfg(test)]
mod tests;
