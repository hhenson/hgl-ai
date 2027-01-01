//! Commit the whole tick before the first run. A later delivery must
//! resume that selection even if the builder's inventory has changed.
//! Its builds are frozen in the delivery. Their recipes come from builders
//! that can be slow or away, so the worker reads those after it.
//! Where each host has its own tester, each platform has its own plan. It is
//! claimed by a compatible tester. A transfer preserves the tick and frozen work.
use super::*;

pub(super) const PLANS: &str = "doc.tester.nightly.";
// Where a plan stands. One of an older tester has no state, and its runs are
// final.
const SELECTING: &str = "selecting";
const CHOOSING: &str = "choosing";
const QUEUING: &str = "queuing";
const QUEUED: &str = "queued";
const REFUSED: &str = "refused";

pub(super) fn open(plan: &Value) -> bool {
    let state = plan["state"].as_str();
    matches!(state, Some(SELECTING | CHOOSING | QUEUING))
}

// Immutable pieces are saved before the conditional plan write. Competing
// transfers of the same data share one document, including on lost replies.
async fn archive(h: &dyn Hub, value: Value) -> Result<Value> {
    use sha2::{Digest, Sha256};
    let digest = hex::encode(Sha256::digest(serde_json::to_vec(&value)?));
    let name = format!("doc.tester.night-data.{digest}");
    match h.doc_create(&name, value).await {
        Ok(_) | Err(HubError::Conflict { .. }) => Ok(name.into()),
        Err(e) => Err(e.into()),
    }
}

/// Keep just the latest transfer inline. A frozen selection may already
/// fill the document, even before the first change of host.
pub(super) async fn compact(h: &dyn Hub, plan: &mut Value) -> Result<()> {
    if let Some(history) = plan["claims"].as_array()
        && history.len() > 1
    {
        let (last, earlier) = history.split_last().unwrap();
        let mut latest = last.clone();
        latest["previous"] = archive(h, Value::Array(earlier.to_vec())).await?;
        plan["claims"] = json!([latest]);
    }
    if serde_json::to_vec(plan)?.len() > hgl_ai_kit::hub::nats::MAX_DOC_BYTES
        && plan["runs"].is_array()
    {
        let runs = plan["runs"].take();
        plan["runs"] = archive(h, runs).await?;
    }
    Ok(())
}

async fn children(h: &dyn Hub, plan: &Value) -> Result<Vec<Value>> {
    let runs = match plan["runs"].as_str() {
        Some(name) => {
            let saved = h.doc_get(name).await?.context("missing night selection")?;
            saved.value
        }
        None => plan["runs"].clone(),
    };
    Ok(serde_json::from_value(runs)?)
}

/// While a plan is queuing children, only a transfer changes its revision.
/// Each transfer saves the outgoing owner's plan revision, so the latest
/// revision before the child create identifies its owner even after a crash.
async fn owner_at(h: &dyn Hub, plan: &Doc, created: Revision) -> Result<Value> {
    if plan.revision < created {
        return Ok(plan.value["host"].clone());
    }
    let mut history = plan.value["claims"].clone();
    let mut before = plan.revision;
    loop {
        let rows = history.as_array().context("missing nightly claims")?;
        for row in rows.iter().rev() {
            let revision: Revision = serde_json::from_value(row["revision"].clone())?;
            ensure!(revision < before, "unordered nightly claims");
            if revision < created {
                return Ok(row["host"].clone());
            }
            before = revision;
        }
        let first = rows.first().context("empty nightly claims")?;
        let name = field(first, "previous")?;
        let saved = h.doc_get(name).await?.context("missing nightly history")?;
        history = saved.value;
    }
}

impl Worker {
    pub(super) async fn plan_night(&self, h: &dyn Hub, m: &Message) -> Result<()> {
        let host = &self.lane.cfg.host;
        let id = &m.env.id;
        let mut name = format!("{PLANS}{id}");
        if h.host().is_some() {
            // A tick from before the hosts had an identity each, given again
            // to a new one, has had its night.
            if h.doc_get(&name).await?.is_some() {
                return Ok(());
            }
            name = format!("{name}.{}", self.lane.here);
        }
        let tick = json!({"env":m.env.fixed(),"body":m.body});
        // Nothing here waits for a hub that is away. The kit gives the tick
        // again, and takes requests until then.
        let platform = json!({"platform":self.lane.here.platform,"arch":self.lane.here.arch});
        let saved = match self.existing_or_peer_claim(h, &name, &platform).await? {
            Some(doc) => doc.value,
            None => {
                // Claim the platform before reading any build. A single shared
                // identity still commits its selection in the original create.
                let plan = if h.host().is_some() {
                    // The fixed envelope omits time, which next_id needs on recovery.
                    json!({"tick":tick,"host":host,"state":SELECTING,
                        "time":utc_stamp(m.env.time),"place":m.place})
                } else {
                    select(h, self, m, &tick).await?
                };
                let plan = checked(plan)?;
                match h.doc_create(&name, plan.clone()).await {
                    Ok(_) => plan,
                    Err(e @ (HubError::Conflict { .. } | HubError::Unreachable { .. })) => {
                        h.doc_get(&name).await?.ok_or(e)?.value
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        };
        ensure!(saved["tick"] == tick, "tick id names another nightly");
        if self.owns(&saved) && saved["state"] != QUEUED {
            if saved["state"] == REFUSED {
                return Err(Refusal(field(&saved, "reason")?.into()).into());
            }
            if saved["state"] == SELECTING {
                self.freeze_night(h, &name).await?;
            }
            self.queue_night(name);
        }
        Ok(())
    }

    /// Delivery and startup recovery can meet on the same claim. Only the
    /// owner scans, and after the revision changes neither path scans again.
    async fn freeze_night(&self, h: &dyn Hub, name: &str) -> Result<()> {
        let _guard = self.queues.get(name.to_owned()).acquire_owned().await?;
        let doc = h.doc_get(name).await?.context("missing nightly claim")?;
        if !self.owns(&doc.value) {
            return Ok(());
        }
        if doc.value["state"] == REFUSED {
            return Err(Refusal(field(&doc.value, "reason")?.into()).into());
        }
        if doc.value["state"] != SELECTING {
            return Ok(());
        }
        let tick = &doc.value["tick"];
        let mut env = tick["env"].clone();
        env["time"] = doc.value["time"].clone();
        let m = Message {
            env: serde_json::from_value(env)?,
            body: tick["body"].clone(),
            place: serde_json::from_value(doc.value["place"].clone())?,
        };
        let selected = select(h, self, &m, tick).await;
        match selected.and_then(checked) {
            Ok(mut plan) => {
                if let Some(history) = doc.value.get("claims") {
                    plan["claims"] = history.clone();
                    compact(h, &mut plan).await?;
                }
                h.doc_update(name, plan, doc.revision).await?;
                Ok(())
            }
            // An oversized selection must not become an endless recovery job.
            Err(e) if e.is::<Refusal>() => {
                let mut refused = json!({"tick":tick,"host":self.lane.cfg.host,
                    "state":REFUSED,"reason":e.to_string()});
                if let Some(history) = doc.value.get("claims") {
                    refused["claims"] = history.clone();
                }
                h.doc_update(name, refused, doc.revision).await?;
                Err(e)
            }
            Err(e) => Err(e),
        }
    }

    /// Finish a saved plan beside the service. Like a run it is active until
    /// then. A stop ends its waits, and the next start takes it up.
    pub(super) fn queue_night(&self, name: String) {
        self.activate(name, |worker, h, name, cancel| async move {
            let work = async {
                let finish = || worker.finish_night(h.as_ref(), &name, &cancel);
                let Err(e) = finish().await else { return };
                tracing::warn!(%name, %e, "nightly plan needs recovery");
                let clock = h.clock();
                let start = clock.now();
                retry_on_clock(clock, start, &name, cancelled(&cancel), || async {
                    finish().await.map(Some)
                })
                .await
            };
            tokio::pin!(work);
            tokio::select! {
                biased;
                _ = worker.quieted() => {}
                () = &mut work => return,
            }
            cancel.cancel();
            work.await
        });
    }

    // The tester bucket orders parent transfers and child creates. Until
    // this marker is cleared no job can start or update the child's revision.
    // Read the parent after the create, including on replay after a crash.
    async fn assign_child(&self, h: &dyn Hub, name: &str, id: &str) -> Result<()> {
        loop {
            let mut child = get(h, id).await?;
            if child.value["status"] != "queued" {
                return Ok(());
            }
            if child.value["night_pending"].is_null() {
                if self.owns(&child.value) {
                    self.for_run(&child.value).dispatch(id.into());
                }
                return Ok(());
            }
            ensure!(child.value["night_pending"] == name, "wrong night");
            let plan = h.doc_get(name).await?.context("missing nightly plan")?;
            // Another writer may already have assigned this child and
            // completed the plan between the two reads.
            if plan.value["state"] == QUEUED {
                return Ok(());
            }
            child.value["host"] = owner_at(h, &plan, child.revision).await?;
            child.value.as_object_mut().unwrap().remove("night_pending");
            let write = h.doc_update(&child.name, child.value, child.revision).await;
            match write {
                Ok(_) | Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    pub(super) async fn finish_night(
        &self,
        h: &dyn Hub,
        name: &str,
        cancel: &Cancel,
    ) -> Result<()> {
        loop {
            let mut doc = h.doc_get(name).await?.context("missing nightly plan")?;
            if !self.owns(&doc.value) || doc.value["state"] == REFUSED {
                return Ok(());
            }
            if doc.value["state"] == SELECTING {
                tokio::select! {
                    biased;
                    _ = cancelled(cancel) => return Ok(()),
                    result = self.freeze_night(h, name) => match result {
                        Err(e) if e.is::<Refusal>() => return Ok(()),
                        other => other?,
                    },
                }
                continue;
            }
            if doc.value["state"] == QUEUED {
                return Ok(());
            }
            let runs = children(h, &doc.value).await?;
            let next = match doc.value["state"].as_str() {
                Some(CHOOSING) => {
                    let chosen = tokio::select! {
                        biased;
                        _ = cancelled(cancel) => return Ok(()),
                        chosen = choose(h, &self.lane, runs) => chosen?,
                    };
                    doc.value["runs"] = chosen.into();
                    compact(h, &mut doc.value).await?;
                    QUEUING
                }
                _ => {
                    for mut run in runs {
                        // Already-created children have their own claim. Only a missing
                        // child starts on the new plan owner.
                        let current = h.doc_get(name).await?;
                        if current.is_none_or(|d| d.revision != doc.revision) {
                            return Ok(());
                        }
                        run["host"] = self.lane.cfg.host.clone().into();
                        let id = field(&run, "id")?.to_owned();
                        let parent = h.host().map(|_| name);
                        match self.queue_for(h, run, false, parent).await {
                            Ok(_) if parent.is_some() => self.assign_child(h, name, &id).await?,
                            Ok(_) => {}
                            Err(e) if e.is::<HubError>() => return Err(e),
                            // No later try would take it, and the others are due.
                            Err(e) => tracing::error!(%id, %e, "nightly run not queued"),
                        }
                    }
                    QUEUED
                }
            };
            doc.value["state"] = next.into();
            match h.doc_update(name, doc.value, doc.revision).await {
                // One that lost the race goes on from what won.
                Ok(_) | Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Take up the plans that an earlier process left unfinished.
    pub(super) async fn restore_nights(&self, h: &dyn Hub) -> Result<()> {
        for name in h.doc_keys(PLANS).await? {
            if *self.stop.borrow() {
                break;
            }
            let Some(doc) = h.doc_get(&name).await? else {
                continue;
            };
            if open(&doc.value) && self.owns(&doc.value) {
                self.queue_night(name);
            }
        }
        Ok(())
    }
}

/// Why a recipe gave no answer, for the log.
fn why(e: &anyhow::Error) -> String {
    crate::redact::single_line(&crate::recipe::told(e), HUB_MESSAGE)
}

fn checked(plan: Value) -> Result<Value> {
    if serde_json::to_vec(&plan)?.len() > hgl_ai_kit::hub::nats::MAX_DOC_BYTES {
        return Err(Refusal("nightly plan exceeds hub document limit".into()).into());
    }
    Ok(plan)
}

/// A run for the newest whole artifact of each unit.
async fn select(h: &dyn Hub, worker: &Worker, m: &Message, tick: &Value) -> Result<Value> {
    let lane = &worker.lane;
    let held = worker
        .builds
        .get_or_try_init(|| h.doc_hold(lane::BUILDS))
        .await?;
    let builds = held.newest().await?;
    // Rebuild the per-unit choices from the refreshed snapshot. A replacement
    // or omission can make an older artifact the newest whole one again.
    let mut newest = BTreeMap::new();
    for (name, doc) in builds.iter() {
        let build = &doc.value;
        if build["purpose"] != "artifact"
            || build["status"] != "pass"
            || !lane.here.runs(build)
            || !build["replaced"].is_null()
            // An omission leaves the artifact incomplete, and no proof.
            || !build["without"].is_null()
        {
            continue;
        }
        // One bad document must not cost the other units their night.
        if let Some(why) = lane.judge_build(name, build) {
            tracing::warn!(%name, %why, "build left out of the night");
            continue;
        }
        // No seat asks for an artifact, and a run for one could not be planned.
        if !matches!(crate::asker::target(build), Ok(None)) {
            tracing::warn!(%name, "build with an asking seat left out of the night");
            continue;
        }
        // The contract does not require a unit, and a run is for one.
        let Some(unit) = build["unit"].as_str() else {
            tracing::warn!(%name, "build without a unit left out of the night");
            continue;
        };
        let k = (field(build, "repo")?, unit);
        let stamp = (field(build, "started_at")?, field(build, "id")?);
        if newest.get(&k).is_none_or(|(s, _)| &stamp > s) {
            newest.insert(k, (stamp, build));
        }
    }
    let mut runs = Vec::new();
    for ((_, build), b) in newest.into_values() {
        let id = next_id(m, build);
        let run = plan::event(h, &lane.cfg.host, &id, m, b)?;
        Worker::check_submission(&run).map_err(refusal)?;
        runs.push(run);
    }
    Ok(json!({"tick":tick,"host":lane.cfg.host,"runs":runs,"state":CHOOSING}))
}

/// Keep the runs whose artifact has a test for the night.
async fn choose(h: &dyn Hub, lane: &Lane, runs: Vec<Value>) -> Result<Vec<Value>> {
    let platform = lane.here.platform.parse().ok();
    let platform = platform.context("unsupported platform")?;
    // Ask for the recipes together: a builder that is away costs the night
    // one wait, not one for each unit.
    let read = runs.into_iter().map(|run| async move {
        let recipe = async {
            // The run does not say which host has the artifact.
            let build = lane.build(h, field(&run, "build")?).await?;
            lane.recipe(h, &build).await
        };
        let recipe = recipe.await;
        (run, recipe)
    });
    let mut kept = Vec::new();
    for (run, recipe) in futures::future::join_all(read).await {
        match recipe {
            Ok(r) if !crate::driver::has_night_tests(&r, platform) => continue,
            Ok(_) => {}
            // The run states what is wrong with its artifact. Leaving it
            // out here would hide a night that was due.
            Err(e) => {
                let build = &run["build"];
                tracing::warn!(%build, why = %why(&e), "night planned without its recipe");
            }
        }
        kept.push(run);
    }
    Ok(kept)
}

#[test]
fn a_refused_recipe_is_logged_without_its_text() {
    let secret = "hunter2-plain-value";
    let long = "x".repeat(4000);
    for (text, told) in [
        (
            format!("repo='demo'\nenv={{A='{secret}' B='{long}'}}\n"),
            "TOML parse error at line 2",
        ),
        (
            format!("repo='demo'\nenv='{secret}'\n"),
            "TOML parse error at line 2",
        ),
        (format!("repo=1\n#{secret}\n"), "TOML parse error at line 1"),
        ("env={}\n".into(), "TOML parse error"),
    ] {
        let e = crate::Recipe::parse(&text).unwrap_err();
        let told_now = why(&e.into());
        assert!(told_now.starts_with(told), "{told_now}");
        assert!(!told_now.contains(secret) && told_now.len() <= HUB_MESSAGE);
    }
    let other = why(&anyhow::anyhow!("token=abc\n{long}"));
    assert!(other.starts_with("[redacted]\\n") && other.len() <= HUB_MESSAGE);
}

/// hgl-ai#4091: the builder that the night waits for can be away for hours.
#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn a_stop_does_not_wait_for_a_night_that_has_no_answer_yet() {
    use crate::examples::Examples;
    use hgl_ai_kit::testing::player::Player;
    let examples = Examples::new();
    let p = Player::new(&examples.roots()).unwrap();
    let hub = p.connect("tester");
    let root = tempfile::tempdir().unwrap();
    let cfg = json!({"host":"test-a","root":root.path()});
    let w = Worker::new(Lane::new(serde_json::from_value(cfg).unwrap()).unwrap());
    let name = format!("{PLANS}tick");
    let run = json!({"id":"20261219-090500-00000a","build":"20261219-090500-ab12cd",
        "repo":"demo","unit":"builder"});
    let plan = json!({"tick":{},"host":"test-a","runs":[run],"state":CHOOSING});
    hub.doc_create(&name, plan.clone()).await.unwrap();
    let records = p.contracts.examples("doc.builder.build.v2").unwrap().0;
    let record = records
        .iter()
        .find(|e| e.file.ends_with("artifact-files.json"));
    let mut build = record.unwrap().value.clone();
    build["id"] = run["build"].clone();
    let key = format!("{}20261219-090500-ab12cd", lane::BUILDS);
    p.connect("builder").doc_create(&key, build).await.unwrap();
    let mut asked = p.connect("builder").requests("builder").await.unwrap();
    w.start(hub.clone()).await.unwrap();
    asked.next().await.unwrap().unwrap();
    assert_eq!(w.at_work(), [name.as_str()]);
    w.quiesce();
    w.drained().await;
    let left = hub.doc_get(&name).await.unwrap().unwrap().value;
    assert_eq!(left, plan);
    w.shutdown().await;
}
