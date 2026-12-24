//! A tester on each of two hosts, with an identity, a root and consumers of
//! its own. One runs what this machine builds, and the other something else.
use super::*;
use crate::config::Peer;

const RUN: &str = "req.tester.run.v1";
const BUILT: &str = "evt.builder.built.v1";
const TICK: &str = "evt.scheduler.tick.v1";
const HERE: &str = "test-a";
const THERE: &str = "test-b";
/// The run of `pack`'s build, by its event.
const TESTED: &str = "doc.tester.run.20261219-101502-3cb902";

struct Fleet {
    e: Examples,
    p: Player,
    manifest: UnitToml,
    built: Value,
    server: tokio::task::JoinHandle<()>,
}

struct Site {
    host: &'static str,
    h: Arc<dyn Hub>,
    w: Worker,
    dir: tempfile::TempDir,
    runs: [(&'static str, Peer); 2],
}

/// Another OS, and this OS on another processor.
fn others() -> [Peer; 2] {
    let native = Peer::here();
    let other = |of: &str, one: &str, two: &str| if of == one { two } else { one }.to_owned();
    [
        Peer {
            platform: other(&native.platform, "linux", "macos"),
            arch: native.arch.clone(),
        },
        Peer {
            arch: other(&native.arch, "x86_64", "aarch64"),
            platform: native.platform,
        },
    ]
}

impl Fleet {
    async fn new() -> Self {
        let e = Examples::new();
        Examples::per_host(&e.roots()[0], "tester", true);
        let manifest = UnitToml::load(&e.manifest()).unwrap();
        let p = Player::new(&e.roots()).unwrap();
        p.limit_reads(&manifest);
        let (built, server) = pack(&p).await;
        Self {
            e,
            p,
            manifest,
            built,
            server,
        }
    }

    fn worker(dir: &Path, host: &str, runs: &[(&str, Peer); 2]) -> Worker {
        let peers: serde_json::Map<_, _> = runs
            .iter()
            .filter(|(name, _)| *name != host)
            .map(|(name, p)| {
                let row = json!({"platform":p.platform,"arch":p.arch});
                ((*name).to_owned(), row)
            })
            .collect();
        let cfg = json!({"host":host,"root":dir,"peers":peers});
        let mut lane = Lane::new(serde_json::from_value(cfg).unwrap()).unwrap();
        lane.here = runs
            .iter()
            .find(|(name, _)| *name == host)
            .unwrap()
            .1
            .clone();
        Worker::new(lane)
    }

    /// `test-a` as this machine, and `test-b` as `other`.
    fn sites(&self, other: &Peer) -> [Site; 2] {
        let runs = [(HERE, Peer::here()), (THERE, other.clone())];
        [HERE, THERE].map(|host| {
            let dir = tempfile::tempdir().unwrap();
            Site {
                host,
                h: Arc::new(self.p.hub.connect(&format!("tester.{host}"))),
                w: Self::worker(dir.path(), host, &runs),
                dir,
                runs: runs.clone(),
            }
        })
    }

    async fn serve(&self, site: &Site) -> Running {
        site.w.start(site.h.clone()).await.unwrap();
        serve(site.h.clone(), &self.e, &site.w).await
    }

    /// The one reply to the request `id`, and who gave it.
    async fn reply(&self, id: &Value) -> (String, Reply) {
        let of = |hub: &hgl_ai_kit::hub::memory::MemoryHub| {
            let mut all = hub.replies();
            all.retain(|(_, m)| m.body["id"] == *id);
            all
        };
        self.p.hub.until(|hub| !of(hub).is_empty()).await;
        let mut all = of(&self.p.hub);
        assert_eq!(all.len(), 1, "{all:?}");
        let (_, m) = all.remove(0);
        (m.env.sender.clone(), Reply::of(&m.body).unwrap().1)
    }

    async fn run(&self, name: &str) -> Value {
        let h = self.p.hub.connect("tester.test-a");
        h.doc_get(name).await.unwrap().unwrap().value
    }

    async fn rows(&self) -> Vec<String> {
        let h = self.p.hub.connect("tester.test-a");
        h.doc_keys("doc.tester.run.").await.unwrap()
    }

    async fn stop(mut self, sites: [Site; 2]) {
        for site in sites {
            site.w.shutdown().await;
        }
        self.server.abort();
        let errors = self.p.check_published(&self.manifest);
        assert!(errors.is_empty(), "{errors:?}");
    }
}

async fn handled(service: &mut Running, place: &Place) {
    let status = service
        .wait(|s| s.handled.iter().any(|(at, _, _)| at == place) || s.stuck.is_some())
        .await;
    assert_eq!(status.stuck, None);
    let (_, _, how) = status
        .handled
        .iter()
        .find(|(at, _, _)| at == place)
        .unwrap();
    assert_eq!(*how, Handled::Done);
}

/// The worker's tester takes the request first, and cannot run it.
#[tokio::test]
async fn a_request_that_the_wrong_host_takes_runs_and_is_answered_once() {
    for other in others() {
        let mut f = Fleet::new().await;
        let [a, b] = f.sites(&other);
        let mut there = f.serve(&b).await;
        let request = requests::custom(&f.p, &f.built);
        let id = &request["env"]["id"];
        let run = format!("doc.tester.run.{}", request["body"]["id"].as_str().unwrap());
        let place = f.p.give_raw(RUN, &request).unwrap();
        there.wait(|s| s.settled.contains(&place)).await;
        assert_eq!(there.status().passed.len(), 1);
        assert!(f.rows().await.is_empty());

        let here = f.serve(&a).await;
        let (sender, reply) = f.reply(id).await;
        assert_eq!(sender, "tester.test-a");
        assert_eq!(reply.state, State::Accepted, "{reply:?}");
        a.w.drained().await;
        // The hub gives the first copy again, also after the deadline.
        f.p.hub.redeliver(&place);
        f.p.clock.set(message(&request).env.until.unwrap());
        let row = f.run(&run).await;
        assert_eq!(row["status"], "pass", "{row}");
        assert_eq!(row["host"], HERE);
        assert_eq!(f.rows().await, [run]);
        let notes = events(&f.p, "note.test");
        assert_eq!(notes.len(), 1);
        assert_eq!(
            notes[0].env.about.as_ref().unwrap().ask.as_deref(),
            id.as_str()
        );
        f.reply(id).await;
        assert!(!b.dir.path().join("index").exists());

        // Its log is where it ran, whoever is asked.
        here.stop().await.unwrap();
        let mut log = fixture(&f.p, "req.tester.log.v1", "step.json");
        log["env"]["until"] = "20270101T000000Z".into();
        log["body"] = json!({"id":row["id"],"step":"unit"});
        let place = f.p.give_raw("req.tester.log.v1", &log).unwrap();
        there.wait(|s| s.settled.contains(&place)).await;
        let here = serve(a.h.clone(), &f.e, &a.w).await;
        let (sender, reply) = f.reply(&log["env"]["id"]).await;
        assert_eq!(sender, "tester.test-a");
        assert_eq!(reply.state, State::Done, "{reply:?}");
        for service in [here, there] {
            service.stop().await.unwrap();
        }
        f.stop([a, b]).await;
    }
}

/// The copy that was passed on is decided once, by the deadline of the asker.
#[tokio::test]
async fn a_passed_request_that_comes_late_keeps_its_first_answer_or_never_runs() {
    for taken in [true, false] {
        let mut f = Fleet::new().await;
        let [a, b] = f.sites(&others()[0]);
        let mut there = f.serve(&b).await;
        let request = requests::custom(&f.p, &f.built);
        let id = &request["env"]["id"];
        let place = f.p.give_raw(RUN, &request).unwrap();
        there.wait(|s| s.settled.contains(&place)).await;
        let until = message(&request).env.until.unwrap();
        if taken {
            // It has done the work when its answer is lost.
            a.w.start(a.h.clone()).await.unwrap();
            f.p.hub.cut("reply.tester.run", 0);
            let service = serve(a.h.clone(), &f.e, &a.w).await;
            service.join().await.unwrap_err();
            a.w.drained().await;
            assert_eq!(events(&f.p, "note.test").len(), 1);
            f.p.clock.set(until);
            // The hub waits for an acknowledgement before it gives it again.
            f.p.clock.advance(chrono::Duration::minutes(2));
        } else {
            f.p.clock.set(until);
            a.w.start(a.h.clone()).await.unwrap();
        }
        let here = serve(a.h.clone(), &f.e, &a.w).await;
        let (sender, reply) = f.reply(id).await;
        a.w.drained().await;
        assert_eq!(sender, "tester.test-a");
        if taken {
            assert_eq!(reply.state, State::Accepted, "{reply:?}");
            assert_eq!(f.rows().await.len(), 1);
        } else {
            assert_eq!(reply.state, State::Refused, "{reply:?}");
            assert!(f.rows().await.is_empty());
        }
        assert_eq!(events(&f.p, "note.test").len(), usize::from(taken));
        for service in [here, there] {
            service.stop().await.unwrap();
        }
        f.stop([a, b]).await;
    }
}

#[tokio::test]
async fn a_build_that_both_are_given_is_tested_once_by_the_host_that_can() {
    for (other, a_first) in others().iter().flat_map(|o| [(o, true), (o, false)]) {
        let mut f = Fleet::new().await;
        let sites = f.sites(other);
        let name = f.built["body"]["id"].as_str().unwrap();
        // Only a run reads the build of an event that no seat asked for.
        let running = f.p.hub.gate(&format!("get:doc.builder.build.{name}"));
        let place = f.p.give_raw(BUILT, &f.built).unwrap();
        let order = if a_first { [0, 1] } else { [1, 0] };
        let mut services = Vec::new();
        for i in order {
            let mut service = f.serve(&sites[i]).await;
            handled(&mut service, &place).await;
            services.push(service);
        }
        assert_eq!(f.run(TESTED).await["host"], HERE);
        // Again while its test runs, and once more when that has ended.
        running.reached().await;
        let busy = f.p.give_raw(BUILT, &f.built).unwrap();
        for service in &mut services {
            handled(service, &busy).await;
        }
        running.open();
        sites[0].w.drained().await;
        let after = f.p.give_raw(BUILT, &f.built).unwrap();
        for service in &mut services {
            handled(service, &after).await;
        }
        for site in &sites {
            site.w.drained().await;
        }
        assert_eq!(f.rows().await, [TESTED]);
        let verdicts = events(&f.p, "evt.tester.verdict");
        assert_eq!(verdicts.len(), 1);
        assert_eq!(verdicts[0].env.sender, "tester.test-a");
        assert_eq!(verdicts[0].body["status"], "pass");
        assert_eq!(events(&f.p, "evt.tester.run").len(), 2);
        assert!(events(&f.p, "evt.tester.not_run").is_empty());
        for service in services {
            service.stop().await.unwrap();
        }
        f.stop(sites).await;
    }
}

/// Two that can run it: the one that saved the run keeps it through a stop.
#[tokio::test]
async fn a_run_that_was_saved_before_a_stop_waits_for_its_owner() {
    let mut f = Fleet::new().await;
    let mut sites = f.sites(&Peer::here());
    let cut = cut::Cut::new(sites[1].h.clone());
    let place = f.p.give_raw(BUILT, &f.built).unwrap();
    // It stops after that write, before it knows of it.
    let held = cut.hold_create_reply(TESTED);
    sites[1].w.start(cut.clone()).await.unwrap();
    let mut writes = sites[1].h.doc_watch(TESTED).await.unwrap();
    let stopped = serve(cut.clone(), &f.e, &sites[1].w).await;
    assert_eq!(writes.next().await.unwrap().unwrap().value["host"], THERE);
    assert!(stopped.stop_unless(std::future::ready(())).await.is_none());
    assert!(held.is_closed());
    sites[1].w.shutdown().await;

    let mut here = f.serve(&sites[0]).await;
    handled(&mut here, &place).await;
    sites[0].w.drained().await;
    let waiting = f.run(TESTED).await;
    assert_eq!(
        (&waiting["status"], &waiting["host"]),
        (&json!("queued"), &json!(THERE))
    );
    assert!(events(&f.p, "evt.tester.run").is_empty());

    // Its lease on the event is over, so that comes again too.
    f.p.clock.advance(chrono::Duration::minutes(2));
    sites[1].w = Fleet::worker(sites[1].dir.path(), THERE, &sites[1].runs);
    let mut there = f.serve(&sites[1]).await;
    handled(&mut there, &place).await;
    sites[1].w.drained().await;
    let verdicts = events(&f.p, "evt.tester.verdict");
    assert_eq!(verdicts.len(), 1);
    assert_eq!(verdicts[0].env.sender, "tester.test-b");
    assert_eq!(events(&f.p, "evt.tester.run").len(), 2);
    for service in [here, there] {
        service.stop().await.unwrap();
    }
    f.stop(sites).await;
}

/// hgl-ai#4311: the tester that has the run is taken out of the settings and does not
/// come back. The other one ends its run, and `again` places it anew.
#[tokio::test]
async fn a_run_of_a_tester_that_is_gone_is_ended_and_runs_at_another() {
    let mut f = Fleet::new().await;
    let mut sites = f.sites(&Peer::here());
    let place = f.p.give_raw(BUILT, &f.built).unwrap();
    let cut = cut::Cut::new(sites[1].h.clone());
    let held = cut.hold_create_reply(TESTED);
    sites[1].w.start(cut.clone()).await.unwrap();
    let mut writes = sites[1].h.doc_watch(TESTED).await.unwrap();
    let stopped = serve(cut.clone(), &f.e, &sites[1].w).await;
    assert_eq!(writes.next().await.unwrap().unwrap().value["host"], THERE);
    assert!(stopped.stop_unless(std::future::ready(())).await.is_none());
    drop(held);
    sites[1].w.shutdown().await;
    // Its sign of life is too old by then.
    f.p.clock.advance(chrono::Duration::hours(3));

    // The settings of the other one name no peer any more.
    let only = [(HERE, Peer::here()), (HERE, Peer::here())];
    sites[0].w = Fleet::worker(sites[0].dir.path(), HERE, &only);
    let mut here = f.serve(&sites[0]).await;
    handled(&mut here, &place).await;
    sites[0].w.drained().await;
    assert_eq!(f.run(TESTED).await["status"], "queued");

    let id = TESTED.strip_prefix("doc.tester.run.").unwrap();
    let mut ov = fixture(&f.p, "override.tester.v2", "end.json");
    ov["env"]["host"] = HERE.into();
    ov["env"]["until"] = "20270101T000000Z".into();
    ov["body"]["item"]["id"] = id.into();
    let reply = ask(&mut f.p, &mut here, "override.tester.v2", &ov).await;
    assert_eq!(reply, Reply::done());
    let ended = f.run(TESTED).await;
    assert_eq!(
        (&ended["status"], &ended["host"]),
        (&json!("not-run"), &json!(THERE))
    );
    assert_eq!(events(&f.p, "evt.tester.not_run").len(), 1);

    let mut again = fixture(&f.p, "req.tester.again.v1", "coordinator.json");
    again["env"]["until"] = "20270101T000000Z".into();
    again["body"]["id"] = id.into();
    let reply = ask(&mut f.p, &mut here, "req.tester.again.v1", &again).await;
    assert_eq!(reply.state, State::Accepted, "{reply:?}");
    sites[0].w.drained().await;
    let verdicts = events(&f.p, "evt.tester.verdict");
    assert_eq!(verdicts.len(), 1);
    assert_eq!(verdicts[0].env.sender, "tester.test-a");
    assert_eq!(verdicts[0].body["status"], "pass");
    here.stop().await.unwrap();
    f.stop(sites).await;
}

#[tokio::test]
async fn an_artifact_that_no_host_can_run_ends_once_as_not_run() {
    for a_first in [true, false] {
        let mut f = Fleet::new().await;
        let [other, nowhere] = others();
        f.built["body"]["arch"] = nowhere.arch.into();
        let sites = f.sites(&other);
        let place = f.p.give_raw(BUILT, &f.built).unwrap();
        let mut services = Vec::new();
        for i in if a_first { [0, 1] } else { [1, 0] } {
            let mut service = f.serve(&sites[i]).await;
            handled(&mut service, &place).await;
            services.push(service);
        }
        for site in &sites {
            site.w.drained().await;
        }
        assert_eq!(f.rows().await, [TESTED]);
        let ended = events(&f.p, "evt.tester.not_run");
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].body["not_run_cause"], "no-tester");
        assert_eq!(
            ended[0].env.sender,
            format!("tester.{}", sites[usize::from(!a_first)].host)
        );
        assert!(events(&f.p, "evt.tester.verdict").is_empty());
        assert!(events(&f.p, "req.builder.artifact").is_empty());
        for service in services {
            service.stop().await.unwrap();
        }
        f.stop(sites).await;
    }
}

/// Each platform has its night, and two testers of one platform share theirs.
#[tokio::test]
async fn one_tick_gives_each_platform_one_night_in_either_order() {
    let native = Peer::here();
    for (other, a_first) in [&others()[0], &native]
        .into_iter()
        .flat_map(|o| [(o, true), (o, false)])
    {
        let mut f = Fleet::new().await;
        let sites = f.sites(other);
        let builder = f.p.connect("builder");
        let first = f.built["body"]["id"].as_str().unwrap();
        let first = format!("doc.builder.build.{first}");
        let mut artifact = builder.doc_get(&first).await.unwrap().unwrap().value;
        artifact["purpose"] = "artifact".into();
        artifact["base_sha"] = artifact["head"].clone();
        for (id, runs) in [
            ("20261219-110000-00000a", &native),
            ("20261219-110000-00000b", other),
        ] {
            artifact["id"] = id.into();
            artifact["platform"] = runs.platform.clone().into();
            artifact["arch"] = runs.arch.clone().into();
            let name = format!("doc.builder.build.{id}");
            builder.doc_create(&name, artifact.clone()).await.unwrap();
        }
        let mut tick = fixture(&f.p, TICK, "slot.json");
        tick["body"]["schedule"] = "nightly".into();
        let place = f.p.give_raw(TICK, &tick).unwrap();
        let mut services = Vec::new();
        for i in if a_first { [0, 1] } else { [1, 0] } {
            let mut service = f.serve(&sites[i]).await;
            handled(&mut service, &place).await;
            sites[i].w.drained().await;
            services.push(service);
        }
        // Both are given it again, now that a newer artifact is there.
        artifact["id"] = "20261219-120000-00000c".into();
        artifact["started_at"] = "20261219T120000Z".into();
        let name = "doc.builder.build.20261219-120000-00000c";
        builder.doc_create(name, artifact).await.unwrap();
        let again = f.p.give_raw(TICK, &tick).unwrap();
        for (service, site) in services.iter_mut().zip(&sites) {
            handled(service, &again).await;
            site.w.drained().await;
        }
        let mut nights: Vec<_> = events(&f.p, "evt.tester.verdict")
            .into_iter()
            .map(|m| {
                assert_eq!(m.body["status"], "pass");
                (m.env.sender, m.body["build"].as_str().unwrap().to_owned())
            })
            .collect();
        nights.sort();
        if *other == native {
            let by = if a_first { HERE } else { THERE };
            assert_eq!(
                nights,
                [(format!("tester.{by}"), "20261219-110000-00000b".to_owned())]
            );
        } else {
            assert_eq!(
                nights,
                [
                    (
                        "tester.test-a".to_owned(),
                        "20261219-110000-00000a".to_owned()
                    ),
                    (
                        "tester.test-b".to_owned(),
                        "20261219-110000-00000b".to_owned()
                    )
                ]
            );
        }
        for service in services {
            service.stop().await.unwrap();
        }
        f.stop(sites).await;
    }
}
