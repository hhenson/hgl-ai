//! A gate's run that still waits when a newer gate build of the same pull request has
//! passed (hgl-ai#4606). Nobody reads its result any more: the lander looks only at the
//! gate on the present `main`. So it ends as not run, and one that has begun goes on.
//!
//! The newest build of each gate is kept in the hub before its run is queued. Each run
//! reads that when it is taken up and after each wait, so neither the order of the events
//! nor a restart matters. The event of the newer build also ends the runs that wait.
//!
//! Only a gate: it names no worker, so the coordinator does not ask for its run again.
use super::*;
use sha2::{Digest, Sha256};

/// What two gate builds have in common if the newer one replaces the other. A run that
/// somebody asked for by hand, by `again` or `fresh`, is not replaced.
fn gate(r: &Value) -> Option<[&Value; 5]> {
    let pr = &r["about"]["pr"];
    let is = r["kind"] == "release"
        && r["purpose"] == "gate"
        && pr.is_u64()
        && r["retry_of"].is_null()
        && r["replaces"].is_null();
    is.then(|| [&r["repo"], pr, &r["unit"], &r["platform"], &r["arch"]])
}

/// The document of the newest build of the gate of `r`, and when the build of `r` was
/// asked for. Builders can finish in another order than they were asked, so that time
/// decides. It is by the sender's clock, so each sender has a document of its own.
/// `build` is the builder's record of it. Its request must be for the pull request that the
/// event names: a time asked for another one says nothing of this gate.
fn asked<'a>(r: &Value, build: &'a Value) -> Option<(String, &'a str)> {
    let gate = gate(r)?;
    let env = &build["asked"]["request"]["env"];
    let about = &env["about"];
    if about["repo"] != r["repo"] || about["pr"] != r["about"]["pr"] {
        return None;
    }
    let (by, at) = (env["sender"].as_str()?, env["time"].as_str()?);
    let slot = hex::encode(Sha256::digest(json!([by, gate]).to_string()));
    Some((format!("doc.tester.gate.{slot}"), at))
}

/// Why the run `r` is not to begin, if a newer build of its gate has passed. `build` is the
/// builder's record of its own. If both were asked for at the same time, both are tested.
async fn why(h: &dyn Hub, r: &Value, build: &Value) -> Result<Option<String>> {
    let Some((name, at)) = asked(r, build) else {
        return Ok(None);
    };
    let newest = h.doc_get(&name).await?;
    let newer = newest.filter(|d| d.value["at"].as_str() > Some(at));
    let by = newer.as_ref().and_then(|d| d.value["build"].as_str());
    Ok(by.map(|by| format!("replaced: build {by} of the same pull request is newer")))
}

/// Refuse to begin the run `r`, as `why` says.
pub(super) async fn check(h: &dyn Hub, r: &Value, build: &Value) -> Result<()> {
    match why(h, r, build).await? {
        Some(why) => Err(anyhow::anyhow!(why)),
        None => Ok(()),
    }
}

/// End the run `id` if it is still queued. This write and the one that starts the run
/// exclude each other. Made twice, it changes nothing more.
async fn end_queued(owner: &Worker, h: &dyn Hub, id: &str, why: &str) -> Result<Doc> {
    let stop = cancel::reason(h, &get(h, id).await?.value).await?;
    amend(h, id, |r| {
        let waits = owner.current(r) && r["status"] == "queued";
        if waits {
            line::clear_finished(r);
            not_run(
                r,
                stop.as_deref().unwrap_or(why),
                stop.as_ref().map(|_| "ended"),
            );
            r["ended_at"] = utc_stamp(h.clock().now()).into();
        }
        Ok(waits)
    })
    .await
}

impl Worker {
    /// The builder's record of the build of `r`, if the run could start from it. One that
    /// could not replaces nothing, and its own run ends with the reason.
    async fn sound_build(&self, h: &dyn Hub, r: &Value) -> Result<Option<Value>> {
        match self.build_of(h, r).await {
            Ok(build) => Ok(Some(build)),
            Err(e) if e.is::<HubError>() => Err(e),
            Err(e) => {
                tracing::warn!(build = %r["build"], %e, "not counted as a build of its gate");
                Ok(None)
            }
        }
    }

    /// The build of `r` has passed. Keep it if it is the newest of its gate.
    pub(super) async fn note_gate(&self, h: &dyn Hub, r: &Value) -> Result<()> {
        if gate(r).is_none() {
            return Ok(());
        }
        let Some(build) = self.sound_build(h, r).await? else {
            return Ok(());
        };
        let Some((name, at)) = asked(r, &build) else {
            return Ok(());
        };
        let newest = json!({"build":r["build"],"at":at});
        loop {
            let written = match h.doc_get(&name).await? {
                None => h.doc_create(&name, newest.clone()).await,
                Some(d) if d.value["at"].as_str() >= Some(at) => return Ok(()),
                Some(d) => h.doc_update(&name, newest.clone(), d.revision).await,
            };
            match written {
                Ok(_) => return Ok(()),
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// `new` is the run of a build that has just passed. End the runs of this tester that
    /// wait with an older build of the same gate.
    pub(super) async fn drop_replaced(&self, h: &dyn Hub, new: &Value) -> Result<()> {
        let Some(slot) = gate(new) else {
            return Ok(());
        };
        for id in self.at_work() {
            // `new` itself looks when it is taken up.
            if new["id"] == *id || crate::build::check_build_id(&id).is_err() {
                continue;
            }
            let Some(d) = h.doc_get(&key(&id)).await? else {
                continue;
            };
            let old = d.value;
            if old["status"] == "queued"
                && self.owns(&old)
                && gate(&old) == Some(slot)
                && let Some(build) = self.sound_build(h, &old).await?
                && let Some(why) = why(h, &old, &build).await?
            {
                self.for_run(&old).drop_queued(h, &id, &why).await?;
            }
        }
        Ok(())
    }

    async fn drop_queued(&self, h: &dyn Hub, id: &str, why: &str) -> Result<()> {
        let d = retry_unreachable(h, id, || end_queued(self, h, id, why)).await?;
        if !self.current(&d.value) || d.value["status"] != "not-run" {
            return Ok(());
        }
        tracing::info!(%id, %why, "a run that waited is dropped");
        // It leaves the line. Its record has the outcome, which its job cannot change.
        let said = async {
            self.end(h, id).await?;
            self.complete(h, id).await
        };
        if let Err(e) = said.await {
            // The job may have left without a word, and the event given again would not
            // find the run. A tester that no longer serves says it at its next start.
            let serving = self.serving.lock().unwrap().clone();
            let Some(bus) = serving else {
                return Err(e);
            };
            tracing::warn!(%id, %e, "publication needs recovery");
            self.retry(bus, id.into(), Recovery::Run);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::examples::Examples;
    use hgl_ai_kit::testing::player::Player;

    const OLD: &str = "20261219-101502-aaaaaa";

    fn worker(dir: &std::path::Path) -> Worker {
        let cfg = json!({"host":"test-a","root":dir});
        Worker::new(Lane::new(serde_json::from_value(cfg).unwrap()).unwrap())
    }

    /// The run `id` of a gate build that was asked for at `time`, with that build's record.
    async fn run(p: &Player, id: &str, build: &str, time: &str) -> Value {
        run_unit(p, id, build, time, "builder").await
    }

    async fn run_unit(p: &Player, id: &str, build: &str, time: &str, unit: &str) -> Value {
        let example = |contract: &str, name: &str| {
            let (ok, _) = p.contracts.examples(contract).unwrap();
            let found = ok.into_iter().find(|e| e.file.ends_with(name));
            found.unwrap().value
        };
        let mut built = example("evt.builder.built.v1", "gate-task.json");
        built["body"]["id"] = build.into();
        built["body"]["unit"] = unit.into();
        built["body"]["platform"] = std::env::consts::OS.into();
        built["body"]["arch"] = std::env::consts::ARCH.into();
        let mut doc = built["body"].clone();
        doc["asked"] = example("doc.builder.build.v2", "gate-pass-replaced.json")["asked"].clone();
        doc["asked"]["request"]["env"]["time"] = time.into();
        doc["asked"]["request"]["env"]["about"] = built["env"]["about"].clone();
        let name = format!("{}{build}", lane::BUILDS);
        p.connect("builder").doc_create(&name, doc).await.unwrap();
        let place = hgl_ai_kit::Place::new("examples", 1);
        let m = Message::decode(&serde_json::to_vec(&built).unwrap(), place).unwrap();
        plan::event(p.connect("tester").as_ref(), "test-a", id, &m, &m.body).unwrap()
    }

    /// Hold each of thirteen synthetic runs at its first scheduling
    /// decision so no place can be reused before all units arrive.
    #[tokio::test(start_paused = true)]
    async fn thirteen_units_of_one_task_can_fill_the_available_places() -> Result<()> {
        let e = Examples::new();
        for slots in [1usize, 2, 13] {
            let p = Player::new(&e.roots()).unwrap();
            let h = p.connect("tester");
            let dir = tempfile::tempdir()?;
            let cfg = json!({"host":"test-a","root":dir.path(),"resources":{"slots":slots}});
            let w = Worker::new(Lane::new(serde_json::from_value(cfg)?)?);
            let mut held = Vec::new();
            let mut started = 0;
            for n in 0..13 {
                let id = format!("20261219-101502-{n:06}");
                let build = format!("20261219-090500-{n:06}");
                let unit = format!("unit-{n}");
                let run = run_unit(&p, &id, &build, "20261219T090000Z", &unit).await;
                assert_eq!(task(&run), Some(json!({"repo":"demo","issue":12})));
                h.doc_create(&key(&id), run).await?;
                // First write records the fingerprint. The next says either
                // running or queued with a reason. No program is launched.
                let point = format!("wrote:{}", key(&id));
                p.hub.gate(&point).open();
                let decision = p.hub.gate(&point);
                let (worker, bus, name) = (w.clone(), h.clone(), id.clone());
                let mut job = Box::pin(async move {
                    let cancel = Cancel::default();
                    let begun = AtomicBool::new(false);
                    worker.run_job(bus, &name, &cancel, &begun, &mut None).await
                });
                tokio::select! {
                    result = &mut job => panic!("ended before admission: {result:?}"),
                    () = decision.reached() => {}
                }
                held.push(job);
                let row = get(h.as_ref(), &id).await?.value;
                if row["status"] == "running" {
                    started += 1;
                } else {
                    assert_eq!(row["status"], "queued");
                    assert!(field(&row, "reason")?.starts_with("waits for a free place"));
                }
            }
            assert_eq!(started, slots);
            assert_eq!(w.line.borrow().counts(), (slots, 13 - slots));
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn an_empty_gate_settles_while_ten_long_runs_hold_the_ordinary_places() -> Result<()> {
        use base64::{Engine, engine::general_purpose::STANDARD};

        let examples = Examples::new();
        let p = Player::new(&examples.roots()).map_err(anyhow::Error::msg)?;
        let h = p.connect("tester");
        let builder = p.connect("builder");
        let dir = tempfile::tempdir()?;
        let cfg =
            json!({"host":"test-a","root":dir.path(),"resources":{"slots":10,"short_slots":1}});
        let w = Worker::new(Lane::new(serde_json::from_value(cfg)?)?);
        let cancel = Cancel::default();
        let mut held = Vec::new();
        for n in 0..10 {
            let turn = w.enter(&format!("long-{n}"));
            turn.acquire(&cancel).await?;
            held.push(turn);
        }
        // Queue an older eligible Ready and leave the long work in place.
        let older = w.enter_run("older-ready", "demo", false);
        w.line
            .send_modify(|line| line.note_test_duration("older-ready", 1_000));
        // No command may start while the records of an earlier tester cannot be read. A gate
        // without work starts none, so it settles all the same (hgl-ai#7288).
        #[cfg(unix)]
        let records = dir.path().join("records");
        #[cfg(unix)]
        {
            if records.exists() {
                std::fs::remove_dir_all(&records)?;
            }
            std::fs::write(&records, b"")?;
            assert!(w.lane.launcher.take_over_beside().is_err());
            assert!(w.lane.launcher.fenced());
        }
        let path = "artifacts/pack/tests.toml";
        let mut requests = builder.requests("builder").await?;
        for (run, build, plan, scope) in [
            (
                OLD,
                "20261219-090500-aaaaaa",
                json!([{"name":"suite","trigger_skip":"main-only"}]),
                "on=['main']",
            ),
            (
                "20261219-101502-bbbbbb",
                "20261219-090500-bbbbbb",
                json!([]),
                if std::env::consts::ARCH == "aarch64" {
                    "arch=['x86_64']"
                } else {
                    "arch=['aarch64']"
                },
            ),
        ] {
            let mut empty = run_unit(&p, run, build, "20261219T090000Z", "repository").await;
            empty["test_plan"] = plan.clone();
            let doc = builder
                .doc_get(&format!("{}{build}", lane::BUILDS))
                .await?
                .unwrap();
            let mut b = doc.value;
            b["test_plan"] = plan.clone();
            b["steps"][0]["artifacts"] = json!([path]);
            builder.doc_update(&doc.name, b, doc.revision).await?;
            h.doc_create(&key(run), empty).await?;

            let answer_recipe = async {
                if run == OLD {
                    let d = requests.next().await.unwrap()?;
                    let m = d.message.as_ref().unwrap();
                    assert_eq!(m.body["step"], path);
                    assert_eq!(w.line.borrow().counts(), (10, 1));
                    builder
                        .answer(m, Reply::refused("temporarily unavailable").body(&m.env.id))
                        .await?;
                    d.ack().await?;
                }
                let d = requests.next().await.unwrap()?;
                let m = d.message.as_ref().unwrap();
                assert_eq!(m.body["step"], path);
                let recipe = format!(
                    "repo='demo'\nunit='repository'\n[[step]]\nname='suite'\nrun='test'\n{scope}\n"
                );
                let value =
                    json!({"size":recipe.len(),"mode":0o644,"data":STANDARD.encode(recipe)});
                builder
                    .answer(m, Reply::value(value).body(&m.env.id))
                    .await?;
                d.ack().await?;
                Ok::<_, anyhow::Error>(())
            };
            let begun = AtomicBool::new(false);
            let mut file = None;
            let unsent = cfg!(unix) && run != OLD;
            if unsent {
                for _ in 0..2 {
                    p.hub.cut("evt.tester.verdict", 0);
                }
            }
            tokio::try_join!(
                w.run_job(h.clone(), run, &cancel, &begun, &mut file),
                answer_recipe
            )?;
            let result = get(h.as_ref(), run).await?.value;
            assert_eq!(result["status"], "pass");
            assert_eq!(result["published"] == true, !unsent);
            assert_eq!(result["total_steps"], plan.as_array().unwrap().len());
            if run == OLD {
                assert_eq!(result["steps"][0]["status"], "skipped");
            }
            assert!(result["taking"].is_null());
            assert_eq!(w.line.borrow().counts(), (10, 1));
        }
        #[cfg(unix)]
        {
            std::fs::remove_file(&records)?;
            w.lane.launcher.take_over_beside()?;
            assert!(!w.lane.launcher.fenced());

            // The result of the second one is not sent yet. The next tester sees its file,
            // and keeps a place for the long run alone.
            let (unsent, long) = ("20261219-101502-bbbbbb", "20261219-101502-eeeeee");
            let long_file = w.lane.live.register(long, 1)?;
            let next = worker(dir.path());
            next.start(h.clone()).await?;
            next.finish_discovery().await;
            assert!(next.is_beside(unsent) && next.is_beside(long));
            assert_eq!(next.line.borrow().running(), [long]);
            next.shutdown().await;
            drop(long_file);
            p.clock.advance(chrono::Duration::seconds(1));
            join_retries(&w.finishing).await;
            assert_eq!(get(h.as_ref(), unsent).await?.value["published"], true);
        }

        let mut build = p
            .contracts
            .examples("doc.builder.build.v2")
            .unwrap()
            .0
            .into_iter()
            .find(|example| example.file.ends_with("ready-worker.json"))
            .unwrap()
            .value;
        build["platform"] = std::env::consts::OS.into();
        build["arch"] = std::env::consts::ARCH.into();
        build["steps"][0]["artifacts"] = json!([path]);
        let mut event = p
            .contracts
            .examples("evt.builder.built.v2")
            .unwrap()
            .0
            .into_iter()
            .find(|example| example.file.ends_with("ready-worker.json"))
            .unwrap()
            .value;
        event["env"]["about"] = build["asked"]["request"]["env"]["about"].clone();
        event["env"]["about"]["ask"] = build["asked"]["request"]["env"]["id"].clone();
        event["body"] = build.clone();
        event["body"].as_object_mut().unwrap().remove("asked");
        let m = Message::decode(
            &serde_json::to_vec(&event)?,
            hgl_ai_kit::Place::new("examples", 1),
        )
        .map_err(anyhow::Error::msg)?;
        let run = "20261219-101502-cccccc";
        let empty = plan::event(h.as_ref(), "test-a", run, &m, &build)?;
        builder
            .doc_create(&format!("{}{}", lane::BUILDS, field(&build, "id")?), build)
            .await?;
        h.doc_create(&key(run), empty).await?;
        let answer_recipe = async {
            let d = requests.next().await.unwrap()?;
            let m = d.message.as_ref().unwrap();
            assert_eq!(m.body["step"], path);
            assert!(get(h.as_ref(), run).await?.value["fingerprint"].is_string());
            assert_eq!(w.line.borrow().counts(), (10, 2));
            let recipe =
                "repo='demo'\nunit='demo'\n[[step]]\nname='suite'\nrun='test'\non=['train']\n";
            let value = json!({"size":recipe.len(),"mode":0o644,"data":STANDARD.encode(recipe)});
            builder
                .answer(m, Reply::value(value).body(&m.env.id))
                .await?;
            d.ack().await?;
            Ok::<_, anyhow::Error>(())
        };
        let begun = AtomicBool::new(false);
        let mut file = None;
        tokio::try_join!(
            w.run_job(h.clone(), run, &cancel, &begun, &mut file),
            answer_recipe
        )?;
        let ready = get(h.as_ref(), run).await?.value;
        assert_eq!(ready["status"], "pass");
        assert_eq!(ready["steps"][0]["left_for"], "train");
        assert!(ready["taking"].is_null());

        let short = w.enter_run("short-gate", "demo", true);
        w.line
            .send_modify(|line| line.note_test_duration("short-gate", 1_000));
        let ready = w.enter_run("long-ready", "demo", false);
        w.line
            .send_modify(|line| line.note_test_duration("long-ready", 1_800_000));
        assert!(futures::poll!(std::pin::pin!(older.acquire(&cancel))).is_pending());
        assert!(futures::poll!(std::pin::pin!(ready.acquire(&cancel))).is_pending());
        short.acquire(&cancel).await?;
        assert_eq!(w.line.borrow().running_short(), ["short-gate"]);
        assert_eq!(w.line.borrow().counts(), (10, 2));
        drop(short);
        drop(older);
        assert!(futures::poll!(std::pin::pin!(ready.acquire(&cancel))).is_pending());
        drop(held.pop());
        ready.acquire(&cancel).await?;
        drop(ready);

        // The next request after the runnable Ready's recipe must be for the
        // other artifact. Refuse it so this test never launches the program.
        let original = get(h.as_ref(), run).await?.value;
        let mut build = w.lane.build(h.as_ref(), field(&original, "build")?).await?;
        let build_id = "20261220-020101-ab0001";
        build["id"] = build_id.into();
        build["asked"]["request"]["body"]["id"] = build_id.into();
        let other = "artifacts/pack/required";
        build["steps"][0]["artifacts"] = json!([path, other]);
        let run = "20261219-101502-dddddd";
        let runnable = plan::event(h.as_ref(), "test-a", run, &m, &build)?;
        builder
            .doc_create(&format!("{}{build_id}", lane::BUILDS), build)
            .await?;
        h.doc_create(&key(run), runnable).await?;

        let answer_pack = async {
            let d = requests.next().await.unwrap()?;
            let m = d.message.as_ref().unwrap();
            assert_eq!(m.body["step"], path);
            assert_eq!(w.line.borrow().counts(), (9, 1));
            let recipe = "repo='demo'\nunit='demo'\n[[step]]\nname='suite'\nrun='test'\n";
            let value = json!({"size":recipe.len(),"mode":0o644,"data":STANDARD.encode(recipe)});
            builder
                .answer(m, Reply::value(value).body(&m.env.id))
                .await?;
            d.ack().await?;

            for _ in 0..w.lane.figures().artifact_tries {
                let d = requests.next().await.unwrap()?;
                let m = d.message.as_ref().unwrap();
                assert_eq!(m.body["step"], other);
                assert_eq!(w.line.borrow().counts(), (10, 0));
                builder
                    .answer(m, Reply::refused("no such artifact").body(&m.env.id))
                    .await?;
                d.ack().await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let begun = AtomicBool::new(false);
        let mut file = None;
        tokio::try_join!(
            w.run_job(h.clone(), run, &cancel, &begun, &mut file),
            answer_pack
        )?;
        let result = get(h.as_ref(), run).await?.value;
        assert_eq!(result["status"], "not-run");
        assert!(
            result["reason"]
                .as_str()
                .unwrap()
                .contains("no such artifact")
        );
        Ok(())
    }

    const LEADER: &str = "20261219-101502-bbbbbb";

    /// A gate run that has the result of another run, which is not sent yet.
    async fn reusing_gate(p: &Player) -> Result<Value> {
        let h = p.connect("tester");
        let build = "20261219-090500-aaaaaa";
        let ready = "20261219-090500-bbbbbb";
        let mut gate = run(p, OLD, build, "20261219T090000Z").await;
        let mut source = run(p, LEADER, ready, "20261219T090000Z").await;
        let builder = p.connect("builder");
        let name = format!("{}{build}", lane::BUILDS);
        let mut gate_build = builder.doc_get(&name).await?.unwrap();
        gate_build.value["reused"] = json!({"from":ready,"host":"host-a","how":"pass"});
        builder
            .doc_update(&name, gate_build.value, gate_build.revision)
            .await?;
        source["purpose"] = "ready".into();
        source["host"] = "test-b".into();
        source["status"] = "pass".into();
        h.doc_create(&key(LEADER), source).await?;
        gate["status"] = "pass".into();
        gate["claims"] = json!([{"host":"test-b"}]);
        gate["reused"] = json!({"from":LEADER,"host":"test-b","how":"pass"});
        h.doc_create(&key(OLD), gate.clone()).await?;
        Ok(gate)
    }

    /// Replace the run whose result the gate has. The ID that the retry of the gate gets.
    async fn replace_leader(h: &dyn Hub) -> Result<String> {
        amend(h, LEADER, |r| {
            r["replaced"] = json!({"by":"20261219-102000-cccccc","override":"fresh-ready"});
            Ok(true)
        })
        .await?;
        let hash = crate::lane::digest(format!("{OLD}:withheld-gate").as_bytes());
        Ok(format!("20261219-101502-{:06x}", hash & 0xffffff))
    }

    async fn withheld_gate(p: &Player, w: &Worker) -> Result<(Value, String)> {
        let h = p.connect("tester");
        let gate = reusing_gate(p).await?;
        let w = w.for_run(&gate);

        p.hub.cut("evt.tester.verdict", 0);
        assert!(w.recover(h.as_ref(), OLD).await.is_err());
        let saved = get(h.as_ref(), OLD).await?.value;
        assert_eq!(saved["sent_end"], true);
        assert_ne!(saved["published"], true);

        Ok((gate, replace_leader(h.as_ref()).await?))
    }

    /// A tester in `dir` that gave the work up and still has to send the result of a gate.
    async fn owing_gate(p: &Player, h: &Bus, dir: &std::path::Path) -> Result<(Worker, Value)> {
        let earlier = worker(dir);
        earlier.start(h.clone()).await?;
        earlier.finish_discovery().await;
        let gate = reusing_gate(p).await?;
        let held = earlier.lane.live.register(OLD, 1)?;
        for _ in 0..2 {
            p.hub.cut("evt.tester.verdict", 0);
        }
        let result = Ok(serde_json::from_value(gate.clone())?);
        let own = earlier.for_run(&gate);
        own.finish_job(h.clone(), OLD, result, Some(held)).await;
        earlier.quiesce();
        earlier.hand_over().await;
        Ok((earlier, gate))
    }

    /// The next tester in `dir`, which has read all runs, and the IDs of those it begins.
    /// Each of these ends at once, or by `drain` alone, also where it is cancelled.
    async fn next_tester(
        h: &Bus,
        dir: &std::path::Path,
        drain: Option<Arc<tokio::sync::Notify>>,
    ) -> Result<(Worker, tokio::sync::mpsc::UnboundedReceiver<Value>)> {
        let (begin, begun) = tokio::sync::mpsc::unbounded_channel();
        let play: lane::Play = Arc::new(move |r| {
            begin.send(r["id"].clone()).unwrap();
            let drain = drain.clone();
            Box::pin(async move {
                if let Some(drain) = drain {
                    drain.notified().await;
                }
                bail!("no steps here")
            })
        });
        let next = worker(dir);
        *next.lane.play.lock().unwrap() = Some(play);
        next.start(h.clone()).await?;
        next.finish_discovery().await;
        assert!(next.is_beside(OLD));
        Ok((next, begun))
    }

    /// hgl-ai#7288: the earlier tester still sends the result of the gate after it gave the
    /// work up, and the next one has read all runs by then.
    #[tokio::test(start_paused = true)]
    async fn a_gate_retry_that_an_earlier_tester_queues_starts_at_the_next_one() -> Result<()> {
        for occupied in [false, true] {
            let e = Examples::new();
            let p = Player::new(&e.roots()).map_err(anyhow::Error::msg)?;
            let h = p.connect("tester");
            let dir = tempfile::tempdir()?;
            let (earlier, gate) = owing_gate(&p, &h, dir.path()).await?;
            let (next, mut begun) = next_tester(&h, dir.path(), None).await?;
            let mut retry = replace_leader(h.as_ref()).await?;
            assert!(h.doc_get(&key(&retry)).await?.is_none());
            if occupied {
                let mut other = plan::repeat(h.as_ref(), "test-b", &retry, &gate);
                other["status"] = "pass".into();
                h.doc_create(&key(&retry), other).await?;
                let hash = u32::from_str_radix(&retry[16..], 16)?;
                retry = format!("{}{:06x}", &retry[..16], (hash + 1) & 0xffffff);
            }

            p.clock.advance(chrono::Duration::seconds(1));
            assert_eq!(begun.recv().await.unwrap(), *retry);
            next.drained().await;
            assert!(begun.try_recv().is_err());
            assert_eq!(get(h.as_ref(), &retry).await?.value["withheld_gate"], OLD);
            assert_eq!(get(h.as_ref(), OLD).await?.value["published"], true);
            earlier.shutdown().await;
            next.shutdown().await;
        }
        Ok(())
    }

    /// The closure at the next tester finds the gate run alone: the retry is written, and
    /// only the earlier tester knows of it. The task is open again before that one goes on.
    #[tokio::test(start_paused = true)]
    async fn a_gate_retry_from_before_a_closure_never_starts() -> Result<()> {
        for case in ["released", "restarted", "taken over"] {
            let e = Examples::new();
            let p = Player::new(&e.roots()).map_err(anyhow::Error::msg)?;
            let h = p.connect("tester");
            let dir = tempfile::tempdir()?;
            let (earlier, gate) = owing_gate(&p, &h, dir.path()).await?;
            let (mut next, mut begun) = next_tester(&h, dir.path(), None).await?;
            let retry = replace_leader(h.as_ref()).await?;
            // Its next write after the retry, before it lets the gate run go.
            let written = p.hub.gate(&format!("put:{}", key(OLD)));
            p.clock.advance(chrono::Duration::seconds(1));
            written.reached().await;

            let t = task(&gate).unwrap();
            close_task(&p, &next, h.as_ref(), &t).await?;
            assert_eq!(get(h.as_ref(), OLD).await?.value["closed"], true);
            assert_eq!(get(h.as_ref(), &retry).await?.value["status"], "queued");
            let peers = case == "taken over";
            if peers {
                transfer(h.as_ref(), &retry).await?;
            }
            let before = get(h.as_ref(), &retry).await?;
            let watched = if peers { OLD } else { &retry };
            let mut rows = h.doc_watch(&key(watched)).await?;
            let mut ended = async |flag: &str| -> Result<Value> {
                loop {
                    let r = rows.next().await.context("no row")??.value;
                    if r[flag] == true {
                        return Ok(r);
                    }
                }
            };
            if case == "restarted" {
                // This start finds the retry in the queue.
                next.shutdown().await;
                (next, begun) = next_tester(&h, dir.path(), None).await?;
                let r = ended("published").await?;
                assert_eq!(
                    (&r["status"], &r["closed"]),
                    (&json!("not-run"), &json!(true))
                );
            }
            written.open();
            let r = ended("gone").await?;
            if peers {
                // The gate's run is gone here, and the peer's run is the peer's to end.
                let after = get(h.as_ref(), &retry).await?;
                assert_eq!(after.revision, before.revision);
            } else {
                assert_eq!(
                    (&r["status"], &r["closed"]),
                    (&json!("not-run"), &json!(true))
                );
                assert_eq!(r["not_run_cause"], "ended");
            }
            next.drained().await;
            assert!(begun.try_recv().is_err());
            earlier.shutdown().await;
            next.shutdown().await;
        }
        Ok(())
    }

    /// The task `t` is over, and then given out again.
    async fn close_task(p: &Player, w: &Worker, h: &dyn Hub, t: &Value) -> Result<()> {
        use crate::examples::{example, message};

        let mut close = example(p, "evt.coordinator.decision.v2", "assign.json");
        close["env"]["about"] = t.clone();
        close["body"]["action"] = "closed".into();
        w.handle(h, &message(&close)).await?;
        closing::open_again(h, t, 2).await
    }

    /// A peer takes the run `id` over, which waits there.
    async fn transfer(h: &dyn Hub, id: &str) -> Result<Doc> {
        amend(h, id, |r| {
            r["claims"] = json!([{"host":"test-a","state":r["status"]}]);
            r["host"] = "test-b".into();
            r["status"] = "queued".into();
            Ok(true)
        })
        .await
    }

    /// The gate's run is let go while an attempt of its retry still ends on this host, at
    /// the next tester or at another earlier one. The retry itself is a peer's by then, and
    /// that one never marks it. Its files here go once the attempt has ended, also by a
    /// start after that, though the task is open again.
    #[tokio::test(start_paused = true)]
    async fn the_files_of_a_gate_retry_outlast_its_attempt_here() -> Result<()> {
        for case in ["at next", "released", "restarted"] {
            let at_next = case == "at next";
            let e = Examples::new();
            let p = Player::new(&e.roots()).map_err(anyhow::Error::msg)?;
            let h = p.connect("tester");
            let dir = tempfile::tempdir()?;
            let (earlier, gate) = owing_gate(&p, &h, dir.path()).await?;
            let retry = replace_leader(h.as_ref()).await?;
            let written = p.hub.gate(&format!("put:{}", key(OLD)));
            p.clock.advance(chrono::Duration::seconds(1));
            written.reached().await;

            let other = worker(dir.path()).lane.clone();
            let held = match at_next {
                true => None,
                false => {
                    other.take(&get(h.as_ref(), &retry).await?.value)?;
                    Some(other.live.register(&retry, 1)?)
                }
            };
            let drain = Arc::new(tokio::sync::Notify::new());
            let (mut next, mut begun) = next_tester(&h, dir.path(), Some(drain.clone())).await?;
            if at_next {
                assert_eq!(begun.recv().await.unwrap(), *retry);
            }
            assert_eq!(next.is_beside(&retry), !at_next);
            let before = transfer(h.as_ref(), &retry).await?;

            if at_next {
                // As a closure that still waits for the attempt leaves it. Nothing has
                // cancelled that here, so its cancellation tells that the release waits.
                publish::mark(h.as_ref(), OLD, "closed").await?;
            } else {
                close_task(&p, &next, h.as_ref(), &task(&gate).unwrap()).await?;
            }
            let attempt = next
                .active
                .lock()
                .unwrap()
                .get(&retry)
                .map(|(c, _)| c.clone());
            assert_eq!(attempt.is_some(), at_next);
            let mut rows = h.doc_watch(&key(OLD)).await?;
            let mut gone = std::pin::pin!(async {
                while rows.next().await.context("no row")??.value["gone"] != true {}
                anyhow::Ok(())
            });
            written.open();
            if let Some(attempt) = attempt {
                assert!(!attempt.is_cancelled());
                tokio::select! {
                    biased;
                    _ = &mut gone => panic!("gone before the attempt of the retry ended"),
                    () = cancelled(&attempt) => {}
                }
                assert!(other.has_output(&retry)?);
                drain.notify_one();
            }
            gone.await?;
            assert_eq!(other.has_output(&retry)?, !at_next);
            if case == "restarted" {
                next.shutdown().await;
                drop(held);
                next = worker(dir.path());
                next.start(h.clone()).await?;
                next.finish_discovery().await;
                assert!(!next.is_beside(&retry));
            } else {
                drop(held);
                // The release has been looked at, and its removal is under way.
                join_retries(&next.retries).await;
            }
            let cleanup = next.cleanups.lock().unwrap().remove(&retry);
            if let Some(cleanup) = cleanup {
                cleanup.job.await?;
            }
            assert!(!other.has_output(&retry)?, "{case}");
            assert_eq!(get(h.as_ref(), &retry).await?.revision, before.revision);
            earlier.shutdown().await;
            next.shutdown().await;
        }
        Ok(())
    }

    async fn close_and_reopen(p: &Player, w: &Worker, h: &dyn Hub, id: &str) -> Result<Value> {
        let t = task(&get(h, id).await?.value).unwrap();
        close_task(p, w, h, &t).await?;
        let ended = get(h, id).await?.value;
        assert_eq!(ended["status"], "not-run");
        assert_eq!(ended["closed"], true);
        assert_eq!(ended["gone"], true);
        Ok(ended)
    }

    #[tokio::test(start_paused = true)]
    async fn a_gate_collision_preserves_a_binding_with_a_lost_create_reply() -> Result<()> {
        let e = Examples::new();
        let p = Player::new(&e.roots()).map_err(anyhow::Error::msg)?;
        let h = p.connect("tester");
        let dir = tempfile::tempdir()?;
        let w = worker(dir.path());
        w.start(h.clone()).await?;
        w.finish_discovery().await;
        let place = w.enter("busy");
        place.acquire(&Cancel::default()).await?;
        let (gate, occupied) = withheld_gate(&p, &w).await?;
        let run = plan::repeat(h.as_ref(), "test-a", &occupied, &gate);
        let binding = "doc.tester.request.occupied";
        let saved = json!({"id":occupied,"submission":run});
        h.doc_create(binding, saved).await?;
        let known = BTreeSet::new();
        let cut = crate::cut::Cut::new(h.clone());
        drop(cut.hold_create_reply(&key(&occupied)));
        let lost = w.restore_binding(cut.as_ref(), binding, &known, None).await;
        assert!(unreachable(&lost.unwrap_err()));
        assert_eq!(get(h.as_ref(), &occupied).await?.value, run);

        // The gate must skip the occupied ID without claiming its pending write.
        w.for_run(&gate).recover(h.as_ref(), OLD).await?;
        assert_eq!(get(h.as_ref(), &occupied).await?.value, run);
        let ended = close_and_reopen(&p, &w, cut.as_ref(), &occupied).await?;
        let resumed = w.restore_binding(h.as_ref(), binding, &known, None).await?;
        assert_eq!(resumed, Some(()));
        assert!(w.at_work().is_empty());
        assert_eq!(get(h.as_ref(), &occupied).await?.value, ended);
        drop(place);
        w.shutdown().await;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn closure_ends_a_gate_retry_whose_create_reply_was_lost_at_startup() -> Result<()> {
        let e = Examples::new();
        let p = Player::new(&e.roots()).map_err(anyhow::Error::msg)?;
        let h = p.connect("tester");
        let dir = tempfile::tempdir()?;
        let (_, retry) = withheld_gate(&p, &worker(dir.path())).await?;
        let cut = crate::cut::Cut::new(h.clone());
        drop(cut.hold_create_reply(&key(&retry)));
        let w = worker(dir.path());
        w.start(cut.clone()).await?;
        w.finish_discovery().await;
        assert_eq!(get(h.as_ref(), &retry).await?.value["status"], "queued");

        let ended = close_and_reopen(&p, &w, cut.as_ref(), &retry).await?;

        // The original gate's publication marks the end of the recovery attempt.
        let mut rows = h.doc_watch(&key(OLD)).await?;
        assert_ne!(rows.next().await.unwrap()?.value["published"], true);
        p.clock.advance(chrono::Duration::seconds(1));
        assert_eq!(rows.next().await.unwrap()?.value["published"], true);
        assert_eq!(get(h.as_ref(), &retry).await?.value, ended);
        assert!(w.at_work().is_empty());
        w.shutdown().await;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn recovery_queues_the_gate_when_its_reused_run_was_replaced() -> Result<()> {
        for replay in [false, true] {
            transferred_gate_retry(replay).await?;
        }
        Ok(())
    }

    async fn transferred_gate_retry(replay: bool) -> Result<()> {
        let e = Examples::new();
        let p = Player::new(&e.roots()).map_err(anyhow::Error::msg)?;
        let h = p.connect("tester");
        let dir = tempfile::tempdir()?;
        let w = worker(dir.path());
        w.start(h.clone()).await?;
        w.finish_discovery().await;
        let (gate, occupied) = withheld_gate(&p, &w).await?;
        let w = w.for_run(&gate);
        let successor = if replay {
            let restoring = worker(dir.path()).for_run(&gate);
            *restoring.intake.lock().await = Intake::starting();
            restoring
        } else {
            w.clone()
        };
        successor
            .intake
            .lock()
            .await
            .reserved
            .insert(occupied.clone());
        let err = successor.recover(h.as_ref(), OLD).await.unwrap_err();
        assert_eq!(err.to_string(), "gate retry id is reserved");
        assert!(h.doc_get(&key(&occupied)).await?.is_none());

        let other = plan::repeat(h.as_ref(), "test-b", &occupied, &gate);
        h.doc_create(&key(&occupied), other.clone()).await?;

        // Give the live job a deterministic stopping point before it fetches output.
        let newer = run(
            &p,
            "20261219-101502-cccccc",
            "20261219-090500-cccccc",
            "20261219T091000Z",
        )
        .await;
        w.note_gate(h.as_ref(), &newer).await?;

        // Lose the final write after the retry has been queued, then take over again.
        p.hub.cut(&key(OLD), 0);
        assert!(successor.recover(h.as_ref(), OLD).await.is_err());
        if replay {
            // Replay during startup must not add a second dispatch.
            p.hub.cut(&key(OLD), 0);
            assert!(successor.recover(h.as_ref(), OLD).await.is_err());
        }
        assert_ne!(get(h.as_ref(), OLD).await?.value["published"], true);
        w.drained().await;

        let rows = records(h.as_ref()).await?;
        let retries: Vec<_> = rows.iter().filter(|r| r["withheld_gate"] == OLD).collect();
        assert_eq!(retries.len(), 1);
        let retry = retries[0];
        assert_ne!(retry["id"], occupied);
        assert_eq!(get(h.as_ref(), &occupied).await?.value, other);
        assert_eq!(retry["build"], gate["build"]);
        assert_eq!(retry["asked"], gate["asked"]);
        assert!(retry["claims"].is_null());
        assert_eq!(retry["status"], if replay { "queued" } else { "not-run" });
        // Startup must retain the retry's own generation and its task entry
        // even though the initial scan missed it.
        if replay {
            let intake = successor.intake.lock().await;
            let id = field(retry, "id")?;
            let name = task(retry).unwrap().to_string();
            let queued = intake.starting.as_ref().unwrap();
            assert_eq!(queued.len(), 1);
            assert_eq!(queued.get(id), Some(&0));
            assert!(intake.by_task.as_ref().unwrap()[&name].contains(id));
        }
        assert!(retry["automatic_retry"].is_null());
        assert!(retry["retry_of"].is_null());
        assert!(retry["reused"].is_null());
        w.recover(h.as_ref(), OLD).await?;
        w.drained().await;
        let ended = get(h.as_ref(), field(retry, "id")?).await?.value;
        assert_eq!(ended["status"], "not-run", "{ended}");
        w.shutdown().await;
        let saved = get(h.as_ref(), OLD).await?.value;
        assert_eq!(saved["status"], "pass");
        assert_eq!(saved["published"], true);
        assert_ne!(saved["sent_verdict"], true);
        let sent = p.hub.stored();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].decode().unwrap().body["event"], "ended");
        assert_eq!(sent[1].decode().unwrap().env.kind, "evt.tester.not_run");
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_pass_of_a_failed_gate_never_starts_tests() -> Result<()> {
        let e = Examples::new();
        let p = Player::new(&e.roots()).unwrap();
        let h = p.connect("tester");
        let dir = tempfile::tempdir()?;
        let w = worker(dir.path());
        w.start(h.clone()).await?;
        let build = "20261219-090500-aaaaaa";
        let reason = "ended: the gate failed on macos-arm64";
        p.connect("lander")
            .doc_create(
                &format!("doc.lander.cancel.{build}"),
                json!({"id":build,"reason":reason}),
            )
            .await?;
        let late = run(&p, OLD, build, "20261219T090000Z").await;
        w.submit(h.as_ref(), late).await?;
        w.drained().await;
        let r = get(h.as_ref(), OLD).await?.value;
        assert_eq!(r["reason"], reason);
        assert_eq!(r["not_run_cause"], "ended");
        assert!(r["starting"].is_null());
        assert_eq!(p.hub.stored().len(), 1);
        assert_eq!(
            p.hub.stored()[0].decode().unwrap().env.kind,
            "evt.tester.not_run"
        );
        w.shutdown().await;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_lander_stop_and_completion_at_the_same_instant_settle_once() -> Result<()> {
        for first in [true, false] {
            let e = Examples::new();
            let p = Player::new(&e.roots()).unwrap();
            let h = p.connect("tester");
            let root = tempfile::tempdir()?;
            let w = worker(root.path());
            w.start(h.clone()).await?;
            let build = "20261219-090500-aaaaaa";
            let mut r = run(&p, OLD, build, "20261219T090000Z").await;
            r["status"] = "running".into();
            h.doc_create(&key(OLD), r.clone()).await?;
            let reason = format!("ended: replaced by {}", "a".repeat(40));
            let example = p
                .contracts
                .examples("req.tester.cancel.v1")
                .unwrap()
                .0
                .pop()
                .unwrap();
            let mut m = Message::decode(
                &serde_json::to_vec(&example.value)?,
                hgl_ai_kit::Place::new("REQ", 1),
            )
            .unwrap();
            m.body = json!({"id":OLD,"reason":reason});
            let stop = async {
                p.connect("lander")
                    .doc_create(
                        &format!("doc.lander.cancel.{build}"),
                        json!({"id":build,"reason":reason}),
                    )
                    .await?;
                w.request(h.as_ref(), &m).await?;
                anyhow::Ok(())
            };
            let mut summary: Summary = serde_json::from_value(r.clone())?;
            summary.status = BuildStatus::Pass;
            let outcome = Ok(summary);
            let finish = w.finish(h.as_ref(), OLD, &outcome);
            if first {
                w.activate(OLD.into(), |_, _, _, cancel| async move {
                    cancelled(&cancel).await;
                });
                tokio::try_join!(biased; stop, finish)?;
                let saved = get(h.as_ref(), OLD).await?.value;
                assert_eq!(saved["status"], "not-run");
                assert_eq!(saved["reason"], reason);
            } else {
                tokio::try_join!(biased; finish, stop)?;
                assert_eq!(get(h.as_ref(), OLD).await?.value["status"], "pass");
            }
            w.request(h.as_ref(), &m).await?;
            let events: Vec<_> = p
                .hub
                .stored()
                .iter()
                .map(|m| m.decode().unwrap().env.kind)
                .collect();
            if first {
                assert_eq!(events, ["evt.tester.not_run"]);
            } else {
                assert_eq!(events, ["evt.tester.run", "evt.tester.verdict"]);
            }
            r["retry_of"] = "20261226-072012-1a477d".into();
            assert_eq!(cancel::reason(h.as_ref(), &r).await?, None);
            r["automatic_retry"] = true.into();
            assert_eq!(cancel::reason(h.as_ref(), &r).await?, Some(reason));
            w.shutdown().await;
        }
        Ok(())
    }

    /// The old run is queued, and the newer build is known. Its run need not be: the
    /// tester can stop at any point after that.
    #[tokio::test(start_paused = true)]
    async fn a_restart_begins_no_queued_run_of_a_replaced_build() {
        let e = Examples::new();
        let p = Player::new(&e.roots()).unwrap();
        let h = p.connect("tester");
        let dir = tempfile::tempdir().unwrap();
        let old = run(&p, OLD, "20261219-090500-aaaaaa", "20261219T090000Z").await;
        let id = "20261219-101502-bbbbbb";
        let new = run(&p, id, "20261219-090500-bbbbbb", "20261219T091000Z").await;
        h.doc_create(&key(OLD), old.clone()).await.unwrap();
        let w = worker(dir.path());
        w.note_gate(h.as_ref(), &new).await.unwrap();
        // The older event again does not take its place.
        w.note_gate(h.as_ref(), &old).await.unwrap();
        let build = w.build_of(h.as_ref(), &new).await.unwrap();
        assert!(why(h.as_ref(), &new, &build).await.unwrap().is_none());
        let mut by_hand = old.clone();
        by_hand["retry_of"] = OLD.into();
        let build = w.build_of(h.as_ref(), &old).await.unwrap();
        assert!(why(h.as_ref(), &old, &build).await.unwrap().is_some());
        assert!(why(h.as_ref(), &by_hand, &build).await.unwrap().is_none());

        w.start(h.clone()).await.unwrap();
        w.drained().await;
        let ended = get(h.as_ref(), OLD).await.unwrap().value;
        assert_eq!(ended["status"], "not-run", "{ended}");
        let why = "replaced: build 20261219-090500-bbbbbb of the same pull request is newer";
        assert_eq!(ended["reason"], why);
        let sent: Vec<_> = p.hub.stored().iter().map(|m| m.decode().unwrap()).collect();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0].env.kind, "evt.tester.not_run");
        w.shutdown().await;
    }

    /// The newer build is known, and its event has not ended this run yet, as after a lost
    /// answer. Meanwhile what the run waited for comes: its place, or another's result.
    #[tokio::test(start_paused = true)]
    async fn a_run_looks_for_a_newer_build_again_after_each_wait() {
        let e = Examples::new();
        for (result, waits) in [
            (false, "waits for a free place"),
            (true, line::WAITS_FOR_RUN),
        ] {
            let p = Player::new(&e.roots()).unwrap();
            let h = p.connect("tester");
            let dir = tempfile::tempdir().unwrap();
            let old = run(&p, OLD, "20261219-090500-aaaaaa", "20261219T090000Z").await;
            let id = "20261219-101502-bbbbbb";
            let new = run(&p, id, "20261219-090500-bbbbbb", "20261219T091000Z").await;
            let w = worker(dir.path());
            let place = w.enter("busy");
            place.acquire(&Cancel::default()).await.unwrap();
            let leader = "20261219-101501-cccccc";
            if result {
                let build = w.build_of(h.as_ref(), &old).await.unwrap();
                let name = crate::admit::identity(&old, &build).unwrap();
                let mut first = old.clone();
                first["id"] = leader.into();
                first["host"] = "test-b".into();
                first["status"] = "running".into();
                first["fingerprint"] = name.clone().into();
                h.doc_create(&key(leader), first).await.unwrap();
                h.doc_create(&name, json!({"id":leader})).await.unwrap();
            }
            h.doc_create(&key(OLD), old).await.unwrap();
            let mut rows = h.doc_watch(&key(OLD)).await.unwrap();
            w.start(h.clone()).await.unwrap();
            loop {
                let row = rows.next().await.unwrap().unwrap().value;
                if row["reason"].as_str().is_some_and(|r| r.starts_with(waits)) {
                    break;
                }
            }
            w.note_gate(h.as_ref(), &new).await.unwrap();
            if result {
                let pass = |r: &mut Value| {
                    r["status"] = "pass".into();
                    Ok(true)
                };
                amend(h.as_ref(), leader, pass).await.unwrap();
            }
            drop(place);
            w.drained().await;
            let ended = get(h.as_ref(), OLD).await.unwrap().value;
            assert_eq!(ended["status"], "not-run", "{waits}: {ended}");
            assert!(
                ended["reason"].as_str().unwrap().starts_with("replaced: "),
                "{waits}: {ended}"
            );
            let sent: Vec<_> = p.hub.stored().iter().map(|m| m.decode().unwrap()).collect();
            assert_eq!(sent.len(), 1, "{waits}: {sent:?}");
            assert_eq!(sent[0].env.kind, "evt.tester.not_run", "{waits}");
            w.shutdown().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_build_whose_record_does_not_fit_its_event_replaces_nothing() {
        let e = Examples::new();
        let edits = [
            ("/id", json!("20261219-090500-cccccc")),
            ("/head", json!("a".repeat(40))),
            ("/base_sha", json!("b".repeat(40))),
            ("/status", json!("fail")),
            ("/asked/request/env/about/pr", json!(35)),
            ("/asked/request/env/about/repo", json!("another")),
        ];
        for (field, other) in edits {
            let p = Player::new(&e.roots()).unwrap();
            let h = p.connect("tester");
            let dir = tempfile::tempdir().unwrap();
            let w = worker(dir.path());
            let old = run(&p, OLD, "20261219-090500-aaaaaa", "20261219T090000Z").await;
            let id = "20261219-101502-bbbbbb";
            let new = run(&p, id, "20261219-090500-bbbbbb", "20261219T091000Z").await;
            let name = format!("{}20261219-090500-bbbbbb", lane::BUILDS);
            let mut record = h.doc_get(&name).await.unwrap().unwrap();
            let sound = record.value.clone();
            *record.value.pointer_mut(field).unwrap() = other;
            let builder = p.connect("builder");
            let wrong = builder.doc_update(&name, record.value, record.revision);
            let revision = wrong.await.unwrap();
            let build = w.build_of(h.as_ref(), &old).await.unwrap();
            w.note_gate(h.as_ref(), &new).await.unwrap();
            let found = why(h.as_ref(), &old, &build).await.unwrap();
            assert_eq!(found, None, "{field}");
            // The same record without the fault counts.
            builder.doc_update(&name, sound, revision).await.unwrap();
            w.note_gate(h.as_ref(), &new).await.unwrap();
            assert!(
                why(h.as_ref(), &old, &build).await.unwrap().is_some(),
                "{field}: the corrected record should replace the old run"
            );
            // Nor is a run dropped by the time of a request for another pull request.
            let mut build = build;
            build["asked"]["request"]["env"]["about"]["pr"] = 35.into();
            assert_eq!(
                why(h.as_ref(), &old, &build).await.unwrap(),
                None,
                "{field}: another pull request should not replace the old run"
            );
        }
    }

    /// Its job has left already, as one does that finds the run ended.
    #[tokio::test(start_paused = true)]
    async fn a_dropped_run_is_said_without_a_restart_when_the_first_send_fails() {
        let e = Examples::new();
        let p = Player::new(&e.roots()).unwrap();
        let h = p.connect("tester");
        let dir = tempfile::tempdir().unwrap();
        let w = worker(dir.path());
        w.start(h.clone()).await.unwrap();
        w.finish_discovery().await;
        let old = run(&p, OLD, "20261219-090500-aaaaaa", "20261219T090000Z").await;
        h.doc_create(&key(OLD), old).await.unwrap();
        p.hub.cut("evt.tester.not_run", 0);
        w.drop_queued(h.as_ref(), OLD, "replaced").await.unwrap();
        assert!(p.hub.stored().is_empty());
        let mut rows = h.doc_watch(&key(OLD)).await.unwrap();
        p.clock.advance(chrono::Duration::seconds(1));
        while rows.next().await.unwrap().unwrap().value["published"] != true {}
        assert_eq!(p.hub.stored().len(), 1);
        w.shutdown().await;
    }
}
