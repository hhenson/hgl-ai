//! A verdict replaced by `fresh`, whose successor did not run and is retried.
use super::*;

#[tokio::test]
async fn retries_of_a_stopped_fresh_run_keep_the_replaced_verdict_out_of_force() {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    let mut p = Player::new(&e.roots()).unwrap();
    p.limit_reads(&manifest);
    let dir = tempfile::tempdir().unwrap();
    let h = p.connect("tester");
    let (mut built, server) = pack(&p).await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    deliver_build(&mut p, &mut service, &built).await;
    w.drained().await;
    let first = events(&p, "evt.tester.verdict")[0].body["id"].clone();
    let record = async |id: &Value| {
        let name = format!("doc.tester.run.{}", id.as_str().unwrap());
        h.doc_get(&name).await.unwrap().unwrap().value
    };
    let read = format!(
        "get:doc.builder.build.{}",
        built["body"]["id"].as_str().unwrap()
    );

    // The successor starts, and is ended before it runs a test.
    let gate = p.hub.gate(&read);
    let mut ov = fixture(&p, "override.tester.v2", "fresh.json");
    ov["body"]["item"]["id"] = first.clone();
    let reply = ask(&mut p, &mut service, "override.tester.v2", &ov).await;
    assert_eq!(reply, Reply::done());
    gate.reached().await;
    let fresh = record(&first).await["replaced"]["by"].clone();
    let _hook = w
        .run_cancel(fresh.as_str().unwrap())
        .hook(move || gate.open());
    let mut end = fixture(&p, "override.tester.v2", "end.json");
    end["body"]["item"]["id"] = fresh.clone();
    let reply = ask(&mut p, &mut service, "override.tester.v2", &end).await;
    assert_eq!(reply, Reply::done());
    assert_eq!(record(&fresh).await["status"], "not-run");

    // Its retry is stopped by a restart, and is retried in turn.
    let request = fixture(&p, "req.tester.again.v1", "deploy.json");
    let again = |old: &Value, id: &str| {
        let mut req = request.clone();
        req["body"]["id"] = old.clone();
        req["env"]["id"] = id.into();
        req
    };
    let retry = again(&fresh, "again-one");
    let gate = p.hub.gate(&read);
    let reply = ask(&mut p, &mut service, "req.tester.again.v1", &retry).await;
    assert_eq!(reply.state, State::Accepted, "{reply:?}");
    let stopped = reply.value.as_ref().unwrap()["id"].clone();
    gate.reached().await;
    let _hook = w
        .run_cancel(stopped.as_str().unwrap())
        .hook(move || gate.open());
    service.stop().await.unwrap();
    w.shutdown().await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    let repeated = ask(&mut p, &mut service, "req.tester.again.v1", &retry).await;
    assert_eq!(repeated, reply.repeated());
    let row = record(&stopped).await;
    assert_eq!(row["status"], "not-run");
    assert_eq!(row["replaces"], first);
    assert_eq!(row["retry_of"], fresh);
    let last = again(&stopped, "again-two");
    let reply = ask(&mut p, &mut service, "req.tester.again.v1", &last).await;
    assert_eq!(reply.state, State::Accepted, "{reply:?}");
    let passed = reply.value.unwrap()["id"].clone();
    w.drained().await;
    let row = record(&passed).await;
    assert_eq!(row["status"], "pass", "{row}");
    assert_eq!(row["reused"], Value::Null);
    assert_eq!(row["replaces"], first);
    assert_eq!(row["retry_of"], stopped);
    assert_eq!(record(&first).await["replaced"]["by"], fresh);

    // The next build of the same work takes the retry's verdict.
    built["env"]["id"] = "same-work".into();
    deliver_build(&mut p, &mut service, &built).await;
    w.drained().await;
    let results = events(&p, "evt.tester.verdict");
    assert_eq!(results.len(), 3);
    assert_eq!(results[1].body["id"], passed);
    assert_eq!(results[2].body["reused"]["from"], passed);
    // Each retry names the verdict out of force and the run that it retries.
    assert_eq!(results[1].body["replaces"], first);
    assert_eq!(results[1].body["retry_of"], stopped);
    for plain in [&results[0], &results[2]] {
        assert_eq!(plain.body.get("replaces"), None);
        assert_eq!(plain.body.get("retry_of"), None);
    }
    let stops = events(&p, "evt.tester.not_run");
    assert_eq!(stops.len(), 2);
    assert_eq!(stops[0].body["id"], fresh);
    assert_eq!(stops[0].body["replaces"], first);
    assert_eq!(stops[0].body.get("retry_of"), None);
    assert_eq!(stops[1].body["id"], stopped);
    assert_eq!(stops[1].body["replaces"], first);
    assert_eq!(stops[1].body["retry_of"], fresh);
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
    let errors = p.check_published(&manifest);
    assert!(errors.is_empty(), "{errors:?}");
}
