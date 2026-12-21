//! The kit closes the delivery hub as soon as unskip returns.
use super::*;

const BUILT: &str = "doc.tester.run.20261219-101502-3cb902";
const NIGHTLY: &str = "doc.tester.run.20261218-170001-12e8ca";
const OVERRIDE: &str = "override.tester.v2";

async fn skip(p: &mut Player, service: &mut Running, event: &Value, key: &str) -> Value {
    p.hub.cut(key, 0);
    let kind = event["env"]["kind"].as_str().unwrap();
    p.give_raw(&format!("{kind}.v1"), event).unwrap();
    let stuck = service.wait(|s| s.stuck.is_some()).await;
    let id = &event["env"]["id"];
    assert_eq!(stuck.stuck.unwrap().0, id.as_str().unwrap());
    let mut unskip = fixture(p, OVERRIDE, "unskip.json");
    unskip["body"]["item"]["id"] = id.clone();
    let mut skip = unskip.clone();
    skip["env"]["id"] = "skip-event".into();
    skip["body"]["way"] = "skip".into();
    assert_eq!(ask(p, service, OVERRIDE, &skip).await, Reply::done());
    assert!(p.connect("tester").doc_get(key).await.unwrap().is_none());
    unskip
}

fn assert_one_pass(p: &Player, key: &str, suite: &str) {
    let runs = events(p, "evt.tester.run");
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].body["event"], "started");
    assert_eq!(runs[1].body["event"], "ended");
    let results = events(p, "evt.tester.verdict");
    assert_eq!(results.len(), 1);
    let pass = &results[0].body;
    assert_eq!(pass["id"], key.strip_prefix("doc.tester.run.").unwrap());
    assert_eq!(pass["status"], "pass");
    assert_eq!(pass["steps"][0]["name"], suite);
    assert_eq!(events(p, "req.builder.artifact").len(), 2);
    assert!(events(p, "evt.tester.not_run").is_empty());
}

#[tokio::test]
async fn unskip_hands_built_and_nightly_runs_to_worker_through_publication_retry() {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    for (key, suite) in [(BUILT, "unit"), (NIGHTLY, "night")] {
        let mut p = Player::new(&e.roots()).unwrap();
        p.limit_reads(&manifest);
        let dir = tempfile::tempdir().unwrap();
        let h = p.connect("tester");
        let (built, server) = pack(&p).await;
        let event = if key == NIGHTLY {
            let builder = p.connect("builder");
            let name = format!(
                "doc.builder.build.{}",
                built["body"]["id"].as_str().unwrap()
            );
            let mut d = builder.doc_get(&name).await.unwrap().unwrap();
            d.value["purpose"] = "artifact".into();
            d.value["base_sha"] = d.value["head"].clone();
            builder
                .doc_update(&name, d.value, d.revision)
                .await
                .unwrap();
            let mut tick = fixture(&p, "evt.scheduler.tick.v1", "slot.json");
            tick["body"]["schedule"] = "nightly".into();
            tick
        } else {
            built
        };
        let cut = cut::Cut::new(h.clone());
        let (w, mut service) = start_on(cut.clone(), &e, dir.path()).await;
        let unskip = skip(&mut p, &mut service, &event, key).await;
        // Hold the worker's claim past fence closure. With a lost create
        // reply the handler itself reads back the run before returning.
        let claim = if key == NIGHTLY {
            drop(cut.hold_create_reply(key));
            p.hub.gate(&format!("put:{key}"))
        } else {
            p.hub.gate(&format!("get:{key}"))
        };
        assert_eq!(
            ask(&mut p, &mut service, OVERRIDE, &unskip).await,
            Reply::done()
        );
        claim.reached().await;
        let queued = h.doc_get(key).await.unwrap().unwrap().value;
        assert_eq!(queued["status"], "queued");
        assert_eq!(queued["asked"]["event"]["id"], event["env"]["id"]);
        p.hub.cut("evt.tester.verdict", 0);
        p.hub.cut("evt.tester.verdict", 0);
        claim.open();
        w.drained().await;
        let run = h.doc_get(key).await.unwrap().unwrap().value;
        assert_eq!(run["status"], "pass", "{run}");
        assert_eq!(run["sent_end"], true);
        assert!(events(&p, "evt.tester.verdict").is_empty());
        let writes = h.doc_watch(key).await.unwrap();
        p.clock.advance(chrono::Duration::seconds(1));
        let published = writes
            .filter(|d| std::future::ready(d.as_ref().unwrap().value["published"] == true))
            .next()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(published.value["sent_verdict"], true);
        assert_eq!(
            ask(&mut p, &mut service, OVERRIDE, &unskip).await,
            Reply::done().repeated()
        );
        assert_one_pass(&p, key, suite);
        service.stop().await.unwrap();
        w.shutdown().await;
        server.abort();
        let errors = p.check_published(&manifest);
        assert!(errors.is_empty(), "{errors:?}");
    }
}

#[tokio::test]
async fn interrupted_unskip_resumes_the_queued_run_once_with_or_without_worker_restart() {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    for restart in [false, true] {
        let mut p = Player::new(&e.roots()).unwrap();
        p.limit_reads(&manifest);
        let dir = tempfile::tempdir().unwrap();
        let h = p.connect("tester");
        let (built, server) = pack(&p).await;
        let mut w = worker(dir.path());
        w.start(h.clone()).await.unwrap();
        // Only the delivery sees the cut. The worker cannot create the run.
        let cut = cut::Cut::new(h.clone());
        let mut service = serve(cut.clone(), &e, &w).await;
        let unskip = skip(&mut p, &mut service, &built, BUILT).await;
        let held = cut.hold_create_reply(BUILT);
        let mut writes = h.doc_watch(BUILT).await.unwrap();
        let before = p.hub.replies().len();
        let place = p.give_raw(OVERRIDE, &unskip).unwrap();
        let queued = writes.next().await.unwrap().unwrap();
        assert_eq!(queued.value["status"], "queued");
        assert!(service.stop_unless(std::future::ready(())).await.is_none());
        assert!(held.is_closed());
        assert!(events(&p, "evt.tester.run").is_empty());

        // Let the abandoned attempt's lease and the kit's retry interval expire.
        p.clock.advance(chrono::Duration::minutes(2));
        if restart {
            w.shutdown().await;
            w = worker(dir.path());
            w.start(h.clone()).await.unwrap();
            w.drained().await;
            assert_one_pass(&p, BUILT, "unit");
        }
        let mut service = serve(h.clone(), &e, &w).await;
        let reply = answer(&p, &mut service, &unskip, before, place).await;
        assert_eq!(reply.state, State::Done, "{reply:?}");
        w.drained().await;
        let settled = h.doc_get(BUILT).await.unwrap().unwrap().value;
        assert_eq!(settled["asked"], queued.value["asked"]);
        assert_eq!(settled["published"], true);
        assert_one_pass(&p, BUILT, "unit");
        service.stop().await.unwrap();
        w.shutdown().await;
        server.abort();
        let errors = p.check_published(&manifest);
        assert!(errors.is_empty(), "{errors:?}");
    }
}
