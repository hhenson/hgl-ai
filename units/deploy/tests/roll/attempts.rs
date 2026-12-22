//! Which attempt is active after a set from an older service is recovered.
use super::*;

async fn edit(f: &Fleet, change: impl FnOnce(&mut Value)) {
    let h = f.hub("deploy");
    let mut doc = h.doc_get(SET).await.unwrap().unwrap();
    change(&mut doc.value);
    f.check("doc.deploy.set.v1", &doc.value);
    h.doc_update(SET, doc.value, doc.revision).await.unwrap();
}

// A tick that asks for one retry, which gets the ID `next`.
async fn retried(f: &Fleet, unit: &str, next: &str) -> (Plan, Message) {
    let tick = f.tick();
    tokio::pin!(tick);
    let again = format!("req.{unit}.again");
    let retry = tokio::select! {
        _ = &mut tick => panic!("asked for no retry"),
        retry = f.answer(unit, &again, json!({"id":next})) => retry,
    };
    (tick.await, retry)
}

#[tokio::test(start_paused = true)]
async fn a_recovered_build_that_never_ran_keeps_its_place_in_time() {
    for (id, newer) in [
        ("20261218-155900-010101", false),
        ("20261218-181000-010101", true),
    ] {
        let (f, running) = memory().await;
        restore_pre_upgrade(&f, false).await;
        let mut doc = store_missing_build(&f).await;
        doc["id"] = json!(id);
        f.hub("builder")
            .doc_create(&format!("doc.builder.build.{id}"), doc)
            .await
            .unwrap();
        edit(&f, |set| set["retries"][id] = json!("builder")).await;
        if newer {
            // The passing build is stale. The retry comes first.
            let next = "20261218-181500-101010";
            let (p, retry) = retried(&f, "builder", next).await;
            assert_eq!(retry.body["id"], id);
            assert!(p.flight.is_none());
            assert!(f.tick().await.flight.is_none(), "the next set agrees");
        } else {
            let p = tokio::select! {
                p = f.tick() => p,
                _ = f.answer("builder", "req.builder.again", Value::Null) => {
                    panic!("retried a superseded build")
                }
            };
            assert_eq!(p.flight.unwrap().op().build, BUILD);
        }
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn an_older_unknown_run_does_not_displace_the_dispatched_retry() {
    let older = "20261218-175000-010101";
    let active = "20261218-181500-101010";
    let (f, running) = memory().await;
    restore_pre_upgrade(&f, false).await;
    legacy_dispatch(&f, active).await;
    store_not_run(&f, older).await;
    edit(&f, |set| set["retries"][older] = json!("tester")).await;
    for _ in 0..2 {
        let p = tokio::select! {
            p = f.tick() => p,
            _ = f.answer("tester", "req.tester.again", Value::Null) => {
                panic!("retried an older run beside the active one")
            }
        };
        assert_eq!(p.runs[BUILD], active);
        assert!(p.retries.is_empty() && p.superseded_runs.contains(older));
        assert!(p.flight.is_none());
    }
    let mut pass = f.work("tester", "run", RUN).await;
    pass["id"] = json!(active);
    f.result(pass).await;
    let p = f.tick().await;
    assert_eq!(p.release.units["builder"].runs["linux-x86_64"], active);
    assert!(p.flight.is_some());
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_newer_unknown_run_is_retried_instead_of_an_older_dispatch() {
    let newer = "20261218-182000-010101";
    let (f, running) = memory().await;
    restore_pre_upgrade(&f, false).await;
    legacy_dispatch(&f, "20261218-181500-101010").await;
    store_not_run(&f, newer).await;
    edit(&f, |set| set["retries"][newer] = json!("tester")).await;
    let next = "20261218-182500-101010";
    let (p, retry) = retried(&f, "tester", next).await;
    assert_eq!(retry.body["id"], newer);
    assert_eq!(p.runs[BUILD], next);
    running.stop().await.unwrap();
}
