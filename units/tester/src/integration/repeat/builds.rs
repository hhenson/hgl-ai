//! A builder's document selects no run until it fits the builder's contract.
use super::*;

const RECIPE: &str = "artifacts/pack/tests.toml";

const DOC: &str = "doc.builder.build.";

/// A second unit's artifact beside the packed one, changed by `edit`.
async fn artifact(p: &Player, built: &Value, id: &str, edit: impl Fn(&mut Value)) -> String {
    let builder = p.connect("builder");
    let first = format!("{DOC}{}", built["body"]["id"].as_str().unwrap());
    let mut doc = builder.doc_get(&first).await.unwrap().unwrap().value;
    doc["id"] = id.into();
    doc["purpose"] = "artifact".into();
    doc["base_sha"] = doc["head"].clone();
    edit(&mut doc);
    let name = format!("{DOC}{id}");
    builder.doc_create(&name, doc).await.unwrap();
    name
}

fn tick(p: &Player) -> Value {
    let mut tick = fixture(p, "evt.scheduler.tick.v1", "slot.json");
    tick["body"]["schedule"] = "nightly".into();
    tick
}

#[tokio::test]
async fn a_night_leaves_out_documents_that_do_not_fit_the_contract() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (built, server) = pack(&p).await;
    let good = "20261219-110000-abcdef";
    artifact(&p, &built, good, |_| {}).await;
    // Each is newer than the good one, and would take a unit's night.
    artifact(&p, &built, "20261219-120000-000001", |d| {
        d.as_object_mut().unwrap().remove("asked");
        d["started_at"] = "20261219T120000Z".into();
    })
    .await;
    artifact(&p, &built, "20261219-120000-000002", |d| {
        d["id"] = good.into();
        d["started_at"] = "20261219T120001Z".into();
    })
    .await;
    artifact(&p, &built, "20261219-120000-000003", |d| {
        d["unit"] = json!(["another"]);
    })
    .await;
    // This one fits the contract, but no seat asks for an artifact.
    artifact(&p, &built, "20261219-120000-000004", |d| {
        d["notify"] = "seat-a".into();
        d["started_at"] = "20261219T120002Z".into();
    })
    .await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    let tick = tick(&p);
    deliver(&mut p, &mut service, "evt.scheduler.tick.v1", &tick).await;
    w.drained().await;
    let verdicts = events(&p, "evt.tester.verdict");
    assert_eq!(verdicts.len(), 1, "{:?}", events(&p, "evt.tester.not_run"));
    assert_eq!(verdicts[0].body["build"], good);
    assert_eq!(events(&p, "evt.tester.run").len(), 2);
    server.abort();
}

#[tokio::test]
async fn a_malformed_document_gives_no_verdict_to_a_request_or_an_event() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (built, server) = pack(&p).await;
    let builder = p.connect("builder");
    let name = format!("{DOC}{}", built["body"]["id"].as_str().unwrap());
    let mut doc = builder.doc_get(&name).await.unwrap().unwrap();
    doc.value.as_object_mut().unwrap().remove("asked");
    builder
        .doc_update(&name, doc.value, doc.revision)
        .await
        .unwrap();
    let (w, mut service) = start(&p, &e, dir.path()).await;
    let request = requests::custom(&p, &built);
    let reply = ask(&mut p, &mut service, "req.tester.run.v1", &request).await;
    assert_eq!(reply.state, State::Refused);
    let reason = reply.reason.unwrap();
    assert!(reason.starts_with("invalid build document"), "{reason}");
    assert!(events(&p, "evt.tester.run").is_empty());

    deliver_build(&mut p, &mut service, &built).await;
    w.drained().await;
    let refused = events(&p, "evt.tester.not_run");
    assert_eq!(refused.len(), 1);
    let reason = refused[0].body["reason"].as_str().unwrap();
    assert!(reason.starts_with("invalid build document"), "{reason}");
    assert!(events(&p, "evt.tester.verdict").is_empty());
    server.abort();
}

#[tokio::test]
async fn a_night_runs_the_newest_whole_artifact_that_has_night_tests() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let day_only = "20261219-130000-00000a";
    let was_nightly = "20261219-090000-00000b";
    let mixed = "20261219-140000-00000c";
    let day = |unit: &str| {
        format!("repo='demo'\nunit='{unit}'\n[[step]]\nname='unit'\nrun='tests/check'\n")
    };
    let night = |unit: &str| {
        let day = day(unit);
        format!("{day}[[step]]\nname='both'\nrun='tests/check'\non=['main','nightly']\n")
    };
    let own = BTreeMap::from([
        (format!("{day_only}:{RECIPE}"), day("day").into_bytes()),
        (format!("{was_nightly}:{RECIPE}"), night("day").into_bytes()),
        (format!("{mixed}:{RECIPE}"), night("mixed").into_bytes()),
    ]);
    let (built, server) = pack_with(&p, own).await;
    let whole = "20261219-110000-abcdef";
    artifact(&p, &built, whole, |_| {}).await;
    artifact(&p, &built, "20261219-120000-000001", |d| {
        d["started_at"] = "20261219T120000Z".into();
        d["without"] = "integration".into();
    })
    .await;
    // The newest artifact has dropped its night tests, so an older one that
    // still has them is not tested in its place.
    for (id, unit) in [(was_nightly, "day"), (day_only, "day"), (mixed, "mixed")] {
        artifact(&p, &built, id, |d| {
            d["unit"] = unit.into();
            d["started_at"] = format!("20261219T{}Z", &id[9..15]).into();
        })
        .await;
    }
    let (w, mut service) = start(&p, &e, dir.path()).await;
    // A release verdict on the same artifacts is not the night's evidence.
    deliver_build(&mut p, &mut service, &built).await;
    w.drained().await;
    let tick = tick(&p);
    deliver(&mut p, &mut service, "evt.scheduler.tick.v1", &tick).await;
    w.drained().await;
    let verdicts = events(&p, "evt.tester.verdict");
    let release = &verdicts[0].body;
    assert_eq!(release["purpose"], "gate");
    assert!(release["replaced"].is_null());
    let nights: Vec<_> = verdicts[1..].iter().map(|m| &m.body).collect();
    let told: std::collections::BTreeMap<_, _> = nights
        .iter()
        .map(|v| {
            assert_eq!(v["purpose"], "nightly");
            assert!(v["reused"].is_null());
            assert_eq!(v["steps"].as_array().unwrap().len(), 1);
            (v["build"].as_str().unwrap(), v["steps"][0]["name"].clone())
        })
        .collect();
    let want = [(whole, json!("night")), (mixed, json!("both"))];
    assert_eq!(told, want.into_iter().collect());
    assert!(events(&p, "evt.tester.not_run").is_empty());
    let reads: Vec<_> = events(&p, "req.builder.artifact")
        .into_iter()
        .filter(|m| m.body["id"] == day_only || m.body["id"] == was_nightly)
        .map(|m| m.body["step"].clone())
        .collect();
    assert_eq!(reads, [json!(RECIPE)], "only the newest recipe is read");
    server.abort();
}

#[tokio::test]
async fn an_unreadable_recipe_still_ends_its_night_in_a_reason() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let id = "20261219-110000-abcdef";
    let long = vec![b' '; crate::recipe::MAX_BYTES as usize + 1];
    let own = BTreeMap::from([(format!("{id}:{RECIPE}"), long)]);
    let (built, server) = pack_with(&p, own).await;
    artifact(&p, &built, id, |_| {}).await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    let tick = tick(&p);
    deliver(&mut p, &mut service, "evt.scheduler.tick.v1", &tick).await;
    w.drained().await;
    let ended = events(&p, "evt.tester.not_run");
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0].body["build"], id);
    server.abort();
}

/// A tick commits its plan for good, so one that this host cannot make yet waits.
#[tokio::test]
async fn a_night_waits_for_a_host_that_cannot_read_the_builders_contract() {
    // The contract, one that it refers to, and the whole directory.
    for lost in [
        "contracts/builder/doc.builder.build.v2.schema.json",
        "contracts/builder/summary.v1.schema.json",
        "contracts",
    ] {
        let e = Examples::new();
        let mut p = Player::new(&e.roots()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (built, server) = pack(&p).await;
        let good = "20261219-110000-abcdef";
        artifact(&p, &built, good, |_| {}).await;
        let (w, mut service) = start(&p, &e, dir.path()).await;
        let (lost, away) = (dir.path().join(lost), dir.path().join("away"));
        std::fs::rename(&lost, &away).unwrap();
        let tick = tick(&p);
        let place = p.give_raw("evt.scheduler.tick.v1", &tick).unwrap();
        let status = service
            .wait(|s| s.stuck.is_some() || !s.handled.is_empty())
            .await;
        let (_, why) = status.stuck.expect("the tick waits");
        assert!(why.starts_with("cannot check build documents"), "{why}");
        let plan = format!("doc.tester.nightly.{}", tick["env"]["id"].as_str().unwrap());
        let h = p.connect("tester");
        assert!(h.doc_get(&plan).await.unwrap().is_none());

        std::fs::rename(&away, &lost).unwrap();
        p.clock.advance(chrono::Duration::minutes(1));
        let status = service
            .wait(|s| s.handled.iter().any(|(at, _, _)| at == &place))
            .await;
        assert_eq!(status.handled.last().unwrap().2, Handled::Done);
        w.drained().await;
        let verdicts = events(&p, "evt.tester.verdict");
        assert_eq!(verdicts.len(), 1);
        assert_eq!(verdicts[0].body["build"], good);
        server.abort();
    }
}

#[tokio::test]
async fn a_slow_recipe_decides_the_night_within_the_configured_wait() {
    for (wait, planned) in [(None, 0), (Some(60), 1)] {
        let e = Examples::new();
        let mut p = Player::new(&e.roots()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (built, server) = pack(&p).await;
        server.abort();
        let _ = server.await;
        let id = "20261219-110000-abcdef";
        artifact(&p, &built, id, |_| {}).await;
        let day = b"repo='demo'\nunit='builder'\n[[step]]\nname='unit'\nrun='tests/check'\n";
        let hub = p.connect("builder");
        let mut asked = hub.requests("builder").await.unwrap();

        let contracts = dir.path().join("contracts");
        Examples::write(&contracts);
        let mut cfg = json!({"host":"test-a","root":dir.path(),"contracts":contracts});
        if let Some(wait) = wait {
            cfg["artifact_wait_seconds"] = wait.into();
        }
        let lane = Lane::new(serde_json::from_value(cfg).unwrap()).unwrap();
        let w = Worker::new(lane);
        let h = p.connect("tester");
        w.start(h.clone()).await.unwrap();
        let mut service = serve(h.clone(), &e, &w).await;
        let tick = tick(&p);
        let place = p.give_raw("evt.scheduler.tick.v1", &tick).unwrap();
        let ask = asked.next().await.unwrap().unwrap();
        p.clock.advance(chrono::Duration::seconds(61));
        if planned == 1 {
            // The wait is over before the answer comes.
            service
                .wait(|s| s.handled.iter().any(|(at, _, _)| at == &place))
                .await;
        }
        let m = ask.message.as_ref().unwrap();
        let value = json!({"size":day.len(),"mode":0o644,"data":STANDARD.encode(day)});
        hub.answer(m, Reply::value(value).body(&m.env.id))
            .await
            .unwrap();
        ask.ack().await.unwrap();
        service
            .wait(|s| s.handled.iter().any(|(at, _, _)| at == &place))
            .await;
        let plan = format!("doc.tester.nightly.{}", tick["env"]["id"].as_str().unwrap());
        let plan = h.doc_get(&plan).await.unwrap().unwrap().value;
        assert_eq!(plan["runs"].as_array().unwrap().len(), planned, "{wait:?}");
        service.stop().await.unwrap();
    }
}

#[tokio::test]
async fn a_recipe_of_another_unit_or_repository_does_not_cancel_the_night() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let day = |repo: &str, unit: &str| {
        format!("repo='{repo}'\nunit='{unit}'\n[[step]]\nname='unit'\nrun='tests/check'\n")
            .into_bytes()
    };
    let ids = ["20261219-110000-00000a", "20261219-120000-00000b"];
    let own = BTreeMap::from([
        (format!("{}:{RECIPE}", ids[0]), day("demo", "another")),
        (format!("{}:{RECIPE}", ids[1]), day("another", "second")),
    ]);
    let (built, server) = pack_with(&p, own).await;
    artifact(&p, &built, ids[0], |_| {}).await;
    artifact(&p, &built, ids[1], |d| d["unit"] = "second".into()).await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    let tick = tick(&p);
    deliver(&mut p, &mut service, "evt.scheduler.tick.v1", &tick).await;
    w.drained().await;
    let mut ended: Vec<_> = events(&p, "evt.tester.not_run")
        .into_iter()
        .map(|m| (m.body["build"].clone(), m.body["reason"].clone()))
        .collect();
    ended.sort_by_key(|(build, _)| build.to_string());
    let why = "test recipe belongs to another unit";
    assert_eq!(ended, ids.map(|id| (json!(id), json!(why))));
    server.abort();
}

#[test]
fn an_artifact_wait_out_of_range_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    for (wait, good) in [(0, false), (1, true), (3600, true), (3601, false)] {
        let cfg = json!({"host":"test-a","root":dir.path(),"contracts":"unused",
            "artifact_wait_seconds":wait});
        let lane = Lane::new(serde_json::from_value(cfg).unwrap());
        assert_eq!(lane.is_ok(), good, "{wait}");
    }
}
