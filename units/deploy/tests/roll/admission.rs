//! A request is queued once, whatever another writer of the set does.
use super::*;

// Another deploy process, as at a restart, saves between the load and the
// save of the request.
async fn interleave(f: &Fleet, times: usize) {
    let h = f.hub("deploy");
    for _ in 0..times {
        let gate = f.memory.as_ref().unwrap().0.gate("put:doc.deploy.set");
        gate.reached().await;
        let (mut p, rev) = Plan::load(h).await.unwrap();
        p.main_versions.insert("tester".into(), OLD.into());
        p.save(h, rev).await.unwrap();
        gate.open();
    }
}

#[tokio::test(start_paused = true)]
async fn a_roll_and_an_override_survive_interleaved_writes_of_the_set() {
    let (f, running) = memory().await;
    f.seed().await;
    f.pin(&["builder", "deploy"]).await;
    f.tick().await;
    let roll = Draft::new("req.deploy.roll", json!({"unit":"builder","version":MAIN})).id("roll");
    let force = json!({"way":"roll","item":{"id":format!("deploy@{MAIN}")},"reason":"no tests"});
    let force = Draft::new("req.deploy.override", force).id("force");
    for (n, draft) in [roll, force].into_iter().enumerate() {
        let h = f.hub(if n == 0 { "deploy" } else { "operator" });
        let ask = || {
            h.request(
                draft.clone(),
                h.clock().now() + chrono::Duration::seconds(30),
            )
        };
        let first = ask();
        tokio::pin!(first);
        tokio::select! {
            answer = &mut first => panic!("answered after one lost write: {answer:?}"),
            () = interleave(&f, 2) => {}
        }
        for answer in [first.await.unwrap(), ask().await.unwrap()] {
            let hgl_ai_kit::Answer::Reply(m) = answer else {
                panic!("no answer")
            };
            assert_ne!(m.body["state"], "refused", "{:?}", m.body);
        }
        let (p, _) = Plan::load(f.hub("deploy")).await.unwrap();
        assert_eq!(p.asks.len(), n + 1);
        assert_eq!(p.main_versions["tester"], OLD, "the other write is kept");
    }
    running.stop().await.unwrap();
}
