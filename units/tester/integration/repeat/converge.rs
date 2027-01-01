//! Another writer changes the run's record between a read and a write.
use super::*;

/// `kept` stands for a flag of another transition. It must survive.
#[tokio::test]
async fn a_conflict_at_any_write_of_a_run_loses_no_flag_outcome_or_flake_sample() {
    let e = Examples::new();
    let mut writes = 0;
    loop {
        let p = Player::new(&e.roots()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let h = p.connect("tester");
        let cut = cut::Cut::new(h.clone());
        let (built, server) = pack(&p).await;
        let w = worker(dir.path());
        w.start(cut.clone()).await.unwrap();
        let ctx = Ctx {
            unit: "tester".into(),
            hub: cut.clone(),
        };
        let tester = Tester::new(Contracts::open(&e.roots()).unwrap(), w.clone());
        let name = "doc.tester.run.20261219-101502-3cb902";
        cut.compete(name, writes, |r| {
            assert_ne!(r["kept"], true);
            r["kept"] = true.into();
        });
        assert_eq!(tester.handle(&ctx, &message(&built)).await, Handled::Done);
        w.drained().await;
        w.shutdown().await;
        server.abort();
        let run = h.doc_get(name).await.unwrap().unwrap().value;
        assert_eq!(run["status"], "pass", "write {writes}: {run}");
        for flag in ["taking", "sent_start", "freed", "sent_verdict", "published"] {
            assert_eq!(run[flag], true, "write {writes}, {flag}: {run}");
        }
        assert_eq!(events(&p, "evt.tester.verdict").len(), 1);
        assert!(events(&p, "evt.tester.not_run").is_empty());
        let rates = crate::flakes::rates(vec![run.clone()], h.clock().now(), |_| true).unwrap();
        assert_eq!(rates["demo/builder"][0].runs, 1, "write {writes}");
        assert_eq!(run["flakes"]["min_runs"], 20);
        if !cut.competed() {
            // Every write of the run has had its turn.
            assert_ne!(run["kept"], true);
            break;
        }
        assert_eq!(run["kept"], true, "write {writes}: {run}");
        writes += 1;
    }
    assert!(writes >= 8, "{writes}");
}

#[tokio::test]
async fn fresh_is_not_refused_for_a_flag_written_before_it() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let h = p.connect("tester");
    let cut = cut::Cut::new(h.clone());
    let (built, server) = pack(&p).await;
    let (w, mut service) = start_on(cut.clone(), &e, dir.path()).await;
    deliver_build(&mut p, &mut service, &built).await;
    w.drained().await;
    let pass = events(&p, "evt.tester.verdict")[0].body["id"].clone();
    let name = format!("doc.tester.run.{}", pass.as_str().unwrap());
    let mut ov = fixture(&p, "override.tester.v2", "fresh.json");
    ov["body"]["item"]["id"] = pass.clone();
    cut.compete(&name, 0, |r| r["kept"] = true.into());
    let before = p.hub.replies().len();
    let place = p.give_raw("override.tester.v2", &ov).unwrap();
    // The second write commits, but its reply and first read are lost.
    tokio::select! {
        _ = cut.read_failed.notified() => {}
        _ = service.wait(|s| s.settled.contains(&place)) => panic!("refused for a flag"),
    }
    p.clock.advance(chrono::Duration::seconds(1));
    let reply = answer(&p, &mut service, &ov, before, place).await;
    assert_eq!(reply, fresh_done(&reply));
    assert!(cut.competed());
    w.drained().await;
    let old = h.doc_get(&name).await.unwrap().unwrap().value;
    assert_eq!(old["kept"], true);
    assert!(old["replaced"].is_object());
    let results = events(&p, "evt.tester.verdict");
    assert_eq!(results.len(), 2);
    assert_eq!(results[1].body["replaces"], pass);
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
}
