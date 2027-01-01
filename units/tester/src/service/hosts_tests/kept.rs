use super::*;

async fn admission(two: &Two, repo: bool) -> (Value, Message) {
    let (record, event) = if repo {
        ("kept-repository.json", "kept-repository.json")
    } else {
        ("gate-accepted.json", "compiled-kept.json")
    };
    let b = two.example("doc.builder.build.v4", record);
    let m = message(&two.example("evt.builder.built.v3", event));
    two.p.clock.set(m.env.time);
    let builder = two.p.connect("builder");
    builder
        .publish(
            Draft::new(&m.env.kind, m.body.clone())
                .v(3)
                .id(&m.env.id)
                .about(m.env.about.clone().unwrap()),
        )
        .await
        .unwrap();
    builder
        .doc_create(
            &format!("{}{}", lane::BUILDS, field(&b, "id").unwrap()),
            b.clone(),
        )
        .await
        .unwrap();
    (b, m)
}

#[tokio::test(start_paused = true)]
async fn watch_claims_only_the_named_run_even_after_expiry() {
    for repo in [false, true] {
        let mut two = Two::new();
        let (h, t) = two.tester("test-a", linux(), &[]);
        let (b, m) = admission(&two, repo).await;
        t.check(&m).unwrap();
        t.jobs.handle(h.as_ref(), &m).await.unwrap();
        assert!(records(h.as_ref()).await.unwrap().is_empty());
        two.p.clock.advance(chrono::Duration::days(2));
        let id = field(&b["gate"], "run").unwrap();
        let mut rows = h.doc_watch(&key(id)).await.unwrap();
        let claimed = tokio::select! {
            _ = t.jobs.watch_builds(&h) => panic!("watch ended"),
            row = rows.next() => row.unwrap().unwrap(),
        };
        let r = &claimed.value;
        let expected = two.example(
            "doc.tester.run.v2",
            if repo {
                "kept-repository.json"
            } else {
                "kept-gate.json"
            },
        );
        for k in [
            "id",
            "build",
            "builder",
            "asked",
            "purpose",
            "kind",
            "full",
            "test_plan",
        ] {
            assert_eq!(r.get(k), expected.get(k), "{k}");
        }
        assert!(lane::landing(r));
        assert_eq!(r["status"], "queued");
        let (other, peer) = two.tester("test-b", linux(), &[]);
        let doc = h
            .doc_get(&format!("{}{}", lane::BUILDS, field(&b, "id").unwrap()))
            .await
            .unwrap()
            .unwrap();
        peer.jobs.take_kept(other.as_ref(), &doc).await.unwrap();
        assert_eq!(
            get(h.as_ref(), id).await.unwrap().revision,
            claimed.revision
        );
        assert_eq!(records(h.as_ref()).await.unwrap().len(), 1);
        if repo {
            let mut changed = r.clone();
            changed["test_plan"].as_array_mut().unwrap().reverse();
            assert!(plan::same_plan(&changed, &b).is_err());
            changed.as_object_mut().unwrap().remove("test_plan");
            assert!(plan::same_plan(&changed, &b).is_err());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn admitted_work_occupies_a_gate_place_and_a_transfer_cannot_repeat_it() {
    let mut two = Two::new();
    let (h, t) = two.tester("test-a", linux(), &[]);
    let (b, m) = admission(&two, false).await;
    let run = t.jobs.kept_run(h.as_ref(), &b, &m).unwrap();
    let id = field(&b["gate"], "run").unwrap();
    h.doc_create(&key(id), run).await.unwrap();
    let point = format!("wrote:{}", key(id));
    two.p.hub.gate(&point).open();
    let decision = two.p.hub.gate(&point);
    let cancel = Cancel::default();
    let begun = AtomicBool::new(false);
    {
        let mut held = None;
        let job = (t.jobs).run_job(h.clone(), id, &cancel, &begun, &mut held);
        tokio::pin!(job);
        tokio::select! {
            result = &mut job => panic!("ended before admission: {result:?}"),
            () = decision.reached() => {}
        }
        assert_eq!(t.jobs.line.borrow().counts(), (1, 0));
        assert_eq!(
            get(h.as_ref(), id).await.unwrap().value["status"],
            "running"
        );
    }
    decision.open();
    let moved = amend(h.as_ref(), id, |r| {
        r["claims"] = json!([{"host":"test-a","state":"running"}]);
        r["status"] = "queued".into();
        r["host"] = "test-b".into();
        Ok(true)
    })
    .await
    .unwrap();
    let (peer, other) = two.tester("test-b", linux(), &[]);
    let worker = other.jobs.for_run(&moved.value);
    let begun = AtomicBool::new(false);
    let result = worker
        .run_job(peer.clone(), id, &cancel, &begun, &mut None)
        .await;
    assert!(!begun.load(Ordering::Relaxed));
    worker
        .finish(peer.as_ref(), id, &Err(result.unwrap_err()))
        .await
        .unwrap();
    assert_eq!(
        get(h.as_ref(), id).await.unwrap().value["status"],
        "not-run"
    );
}

#[tokio::test(start_paused = true)]
async fn handoff_must_match_the_compile_and_event() {
    let mut two = Two::new();
    let (h, t) = two.tester("test-a", linux(), &[]);
    let (b, m) = admission(&two, true).await;
    for path in [
        "/gate/event",
        "/gate/request/body/tree",
        "/gate/request/body/stack",
        "/asked/request/body/base",
        "/steps/0/name",
        "/gate/request/env/host",
    ] {
        let mut bad = b.clone();
        *bad.pointer_mut(path).unwrap() = "other".into();
        assert!(t.jobs.kept_run(h.as_ref(), &bad, &m).is_err(), "{path}");
    }
}

#[tokio::test(start_paused = true)]
async fn the_named_run_durably_ends_before_publication_even_on_cancellation() {
    for cancelled in [false, true] {
        let mut two = Two::new();
        let (h, t) = two.tester("test-a", linux(), &[]);
        let (b, m) = admission(&two, false).await;
        let id = field(&b["gate"], "run").unwrap();
        let mut r = t.jobs.kept_run(h.as_ref(), &b, &m).unwrap();
        r["status"] = "running".into();
        h.doc_create(&key(id), r).await.unwrap();
        if cancelled {
            let build = field(&b, "id").unwrap();
            two.p
                .connect("lander")
                .doc_create(
                    &format!("doc.lander.cancel.{build}"),
                    json!({"id":build,"reason":"ended: the gate failed on macos-arm64"}),
                )
                .await
                .unwrap();
        }
        let example = two.example("doc.tester.run.v2", "kept-gate.json");
        let outcome = Ok(serde_json::from_value::<Summary>(example).unwrap());
        t.jobs.finish(h.as_ref(), id, &outcome).await.unwrap();
        let saved = get(h.as_ref(), id).await.unwrap().value;
        assert_eq!(saved["published"], true);
        assert!(saved["ended_at"].is_string());
        assert_eq!(saved["status"], if cancelled { "not-run" } else { "pass" });
        let suffix = if cancelled { "n" } else { "v" };
        let event = h
            .fetch(&format!("run-{id}-{suffix}"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event.body["status"], saved["status"]);
        assert_eq!(event.body["steps"], saved["steps"]);
        assert_eq!(event.body["steps"].as_array().unwrap().len(), 2);
        assert!(event.body.get("test_plan").is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn recovery_publishes_the_skip_once_and_refuses_both_retries() {
    let mut two = Two::new();
    let (h, t) = two.tester("test-a", linux(), &[]);
    let (b, m) = admission(&two, true).await;
    let mut run = t.jobs.kept_run(h.as_ref(), &b, &m).unwrap();
    let id = field(&b["gate"], "run").unwrap();
    let example = two.example("doc.tester.run.v2", "kept-repository.json");
    for k in [
        "status",
        "steps",
        "recipe_rev",
        "ended_at",
        "tests",
        "wall_ms",
    ] {
        run[k] = example[k].clone();
    }
    h.doc_create(&key(id), run).await.unwrap();
    for _ in 0..2 {
        t.jobs.recover(h.as_ref(), id).await.unwrap();
    }
    let verdict = h.fetch(&format!("run-{id}-v")).await.unwrap().unwrap();
    assert_eq!(verdict.body["steps"], example["steps"]);
    assert!(verdict.body.get("test_plan").is_none());
    let (request, way) = overriding(&two, "fresh", id);
    let WayOutcome::Refused(why) = t.way(&ctx(&h), &request, &way).await else {
        panic!("fresh accepted")
    };
    assert!(why.contains("new kept build"), "{why}");
    let mut again = message(&two.example("req.tester.again.v1", "coordinator.json"));
    again.body["id"] = id.into();
    two.p.clock.set(again.env.time);
    let why = t
        .jobs
        .request(h.as_ref(), &again)
        .await
        .unwrap_err()
        .to_string();
    assert!(why.contains("new kept build"), "{why}");
    assert_eq!(records(h.as_ref()).await.unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn replacing_the_reused_result_never_queues_a_second_gate() {
    let mut two = Two::new();
    let (h, t) = two.tester("test-a", linux(), &[]);
    let (b, _) = admission(&two, false).await;
    let mut run = two.example("doc.tester.run.v2", "kept-gate.json");
    let id = field(&b["gate"], "run").unwrap();
    run["reused"] = json!({"host":"test-b","from":OLD,"how":"pass"});
    h.doc_create(&key(id), run).await.unwrap();
    h.doc_create(
        &key(OLD),
        json!({"id":OLD,"replaced":{"by":"20261219-102000-cccccc"}}),
    )
    .await
    .unwrap();
    t.jobs.recover(h.as_ref(), id).await.unwrap();
    let saved = get(h.as_ref(), id).await.unwrap().value;
    assert_eq!(saved["published"], true);
    assert_ne!(saved["sent_verdict"], true);
    assert_eq!(records(h.as_ref()).await.unwrap().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn recovery_never_publishes_a_verdict_for_a_different_frozen_plan() {
    let mut two = Two::new();
    let (h, t) = two.tester("test-a", linux(), &[]);
    let (b, _) = admission(&two, true).await;
    let mut run = two.example("doc.tester.run.v2", "kept-repository.json");
    plan::same_plan(&run, &b).unwrap();
    run["test_plan"][1]
        .as_object_mut()
        .unwrap()
        .remove("trigger_skip");
    let id = field(&b["gate"], "run").unwrap();
    h.doc_create(&key(id), run).await.unwrap();
    t.jobs.recover(h.as_ref(), id).await.unwrap();
    assert_eq!(
        get(h.as_ref(), id).await.unwrap().value["status"],
        "not-run"
    );
    assert!(h.fetch(&format!("run-{id}-n")).await.unwrap().is_some());
}

#[tokio::test(start_paused = true)]
async fn uncertain_work_ends_without_a_verdict_or_relaunch() {
    let mut two = Two::new();
    let (h, t) = two.tester("test-a", linux(), &[]);
    let (b, m) = admission(&two, false).await;
    let mut r = t.jobs.kept_run(h.as_ref(), &b, &m).unwrap();
    let id = field(&r, "id").unwrap().to_owned();
    r["status"] = "running".into();
    h.doc_create(&key(&id), r).await.unwrap();
    t.jobs.recover(h.as_ref(), &id).await.unwrap();
    let ended = get(h.as_ref(), &id).await.unwrap().value;
    assert_eq!(ended["status"], "not-run");
    assert_eq!(ended["published"], true);
    assert!(h.fetch(&format!("run-{id}-n")).await.unwrap().is_some());
    assert!(
        !two.p
            .hub
            .stored()
            .iter()
            .any(|s| s.decode().unwrap().env.kind == "evt.tester.verdict")
    );
}

#[test]
fn packed_recipe_must_match_revision_and_order() {
    let two = Two::new();
    let mut b = two.example("doc.builder.build.v4", "gate-accepted.json");
    let mut r = two.example("doc.tester.run.v2", "kept-gate.json");
    r["worktree_trigger"] = "full".into();
    let recipe = crate::recipe::Recipe::parse(
        "repo='demo'\nunit='builder'\n[[step]]\nname='contract'\nrun='tests/contract'\n\
        [[step]]\nname='crate-lists'\nrun='tests/crate-lists'\n",
    )
    .unwrap();
    let opts = crate::driver::Options {
        release: true,
        train: true,
        ..Default::default()
    };
    plan::check_pack(&r, &b, &recipe, 7, &opts).unwrap();
    assert!(plan::check_pack(&r, &b, &recipe, 8, &opts).is_err());
    b["gate"]["request"]["body"]["plan"]
        .as_array_mut()
        .unwrap()
        .reverse();
    assert!(plan::check_pack(&r, &b, &recipe, 7, &opts).is_err());
}

#[tokio::test(start_paused = true)]
async fn the_builder_can_correlate_the_event_only_to_the_compile_request() {
    let mut two = Two::new();
    let (h, t) = two.tester("test-a", linux(), &[]);
    let (b, mut m) = admission(&two, true).await;
    let ask = field(&b["asked"]["request"]["env"], "id").unwrap();
    m.env.about.as_mut().unwrap().ask = Some(ask.into());
    let run = t.jobs.kept_run(h.as_ref(), &b, &m).unwrap();
    Worker::check_submission(&run).unwrap();
    m.env.about.as_mut().unwrap().ask = Some("other".into());
    assert!(t.jobs.kept_run(h.as_ref(), &b, &m).is_err());
}

#[tokio::test(start_paused = true)]
async fn a_retry_must_trace_to_the_compile_that_was_asked_for() {
    let mut two = Two::new();
    let (h, t) = two.tester("test-a", linux(), &[]);
    let mut child = two.example("doc.builder.build.v4", "gate-accepted.json");
    let mut event = message(&two.example("evt.builder.built.v3", "compiled-kept.json"));
    two.p.clock.set(event.env.time);
    let mut first = child.clone();
    first.as_object_mut().unwrap().remove("gate");
    two.p
        .connect("builder")
        .doc_create(
            &format!("{}{}", lane::BUILDS, field(&first, "id").unwrap()),
            first,
        )
        .await
        .unwrap();
    let parent = child["id"].clone();
    let id = "20261218-164115-a70107";
    child["id"] = id.into();
    child["gate"]["request"]["body"]["build"] = id.into();
    child["gate"]["event"] = "retry-compiled".into();
    event.body["id"] = id.into();
    let builder = two.p.connect("builder");
    builder
        .publish(
            Draft::new(event.env.kind, event.body)
                .v(3)
                .id("retry-compiled")
                .about(event.env.about.unwrap()),
        )
        .await
        .unwrap();
    let name = format!("{}{id}", lane::BUILDS);
    builder.doc_create(&name, child).await.unwrap();
    let mut d = h.doc_get(&name).await.unwrap().unwrap();
    for wrong in [Value::Null, json!(id), json!(OLD)] {
        d.value["reservation_parent"] = wrong;
        assert!(t.jobs.take_kept(h.as_ref(), &d).await.is_err());
        assert!(records(h.as_ref()).await.unwrap().is_empty());
    }
    d.value["reservation_parent"] = parent;
    builder
        .doc_update(&name, d.value, d.revision)
        .await
        .unwrap();
    let d = h.doc_get(&name).await.unwrap().unwrap();
    t.jobs.take_kept(h.as_ref(), &d).await.unwrap();
    let run = get(h.as_ref(), field(&d.value["gate"], "run").unwrap())
        .await
        .unwrap()
        .value;
    assert_eq!(run["build"], id);
    assert_eq!(run["asked"]["event"]["id"], "retry-compiled");
}

#[tokio::test(start_paused = true)]
async fn a_missing_event_ends_the_named_run_without_queueing_work() {
    let mut two = Two::new();
    let (h, t) = two.tester("test-a", linux(), &[]);
    let b = two.example("doc.builder.build.v4", "kept-repository.json");
    let name = format!("{}{}", lane::BUILDS, field(&b, "id").unwrap());
    let id = field(&b["gate"], "run").unwrap();
    two.p
        .connect("builder")
        .doc_create(&name, b.clone())
        .await
        .unwrap();
    let d = h.doc_get(&name).await.unwrap().unwrap();
    for _ in 0..2 {
        t.jobs.take_kept(h.as_ref(), &d).await.unwrap();
    }
    let r = get(h.as_ref(), id).await.unwrap().value;
    assert_eq!(r["status"], "not-run");
    assert_eq!(r["published"], true);
    assert_eq!(r["asked"]["event"]["id"], b["gate"]["event"]);
    assert_eq!(r["test_plan"], b["gate"]["request"]["body"]["plan"]);
    assert!(r["starting"].is_null());
    assert!(h.fetch(&format!("run-{id}-n")).await.unwrap().is_some());
    assert_eq!(records(h.as_ref()).await.unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_saved_pass_needs_the_public_runs_frozen_plan() {
    let mut two = Two::new();
    let (h, t) = two.tester("test-a", linux(), &[]);
    let (b, _) = admission(&two, true).await;
    let id = field(&b["gate"], "run").unwrap();
    let mut r = two.example("doc.tester.run.v2", "kept-repository.json");
    let pass: Summary = serde_json::from_value(r.clone()).unwrap();
    r["taking"] = true.into();
    r["status"] = "running".into();
    r.as_object_mut().unwrap().remove("test_plan");
    let dir = t.jobs.lane.take(&r).unwrap();
    crate::store::write_final(&dir, &pass).unwrap();
    assert!(t.jobs.lane.saved_result(&r).unwrap().is_some());
    h.doc_create(&key(id), r).await.unwrap();
    t.jobs.recover(h.as_ref(), id).await.unwrap();
    let saved = get(h.as_ref(), id).await.unwrap().value;
    assert_eq!(saved["status"], "not-run");
    assert_ne!(saved["sent_verdict"], true);
}

#[test]
fn a_pass_cannot_omit_or_defer_admitted_work() {
    let two = Two::new();
    let b = two.example("doc.builder.build.v4", "kept-repository.json");
    let r = two.example("doc.tester.run.v2", "kept-repository.json");
    let pass: Summary = serde_json::from_value(r.clone()).unwrap();
    plan::check_result(&r, &b, &pass).unwrap();
    for (index, key, value) in [
        (0usize, "status", "skipped"),
        (0, "status", "fail"),
        (0, "selection", "unrelated"),
        (1, "left_for", "train"),
    ] {
        let mut bad = r.clone();
        bad["steps"][index][key] = value.into();
        let result = serde_json::from_value(bad).unwrap();
        assert!(
            plan::check_result(&r, &b, &result).is_err(),
            "{key} {value}"
        );
    }
}

#[test]
fn a_real_failure_can_stop_an_admitted_sibling() {
    let two = Two::new();
    let b = two.example("doc.builder.build.v4", "gate-accepted.json");
    let r = two.example("doc.tester.run.v2", "kept-gate.json");
    let mut s: Summary = serde_json::from_value(r.clone()).unwrap();
    s.status = BuildStatus::Fail;
    s.steps[0].status = StepStatus::Fail;
    s.steps[1].status = StepStatus::NotRun;
    plan::check_result(&r, &b, &s).unwrap();
    s.steps[1].status = StepStatus::Skipped;
    s.steps[1].reason = Some("needs step contract, which did not pass".into());
    plan::check_result(&r, &b, &s).unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_compacted_failure_keeps_its_verdict_on_recovery() {
    let mut two = Two::new();
    let (h, t) = two.tester("test-a", linux(), &[]);
    let (b, _) = admission(&two, false).await;
    let id = field(&b["gate"], "run").unwrap();
    let mut run = two.example("doc.tester.run.v2", "kept-gate.json");
    run["status"] = "fail".into();
    run["steps"][0]["status"] = "fail".into();
    run["steps"][0]["artifacts"] = json!(["x".repeat(RUN_LIMIT)]);
    run["steps"][1]["status"] = "skipped".into();
    run["steps"][1]["reason"] = "needs step contract, which did not pass".into();

    fit_result(&mut run).unwrap();
    assert_eq!(run["status"], "fail");
    assert!(run["steps"][1].get("reason").is_none());
    h.doc_create(&key(id), run.clone()).await.unwrap();
    t.jobs.recover(h.as_ref(), id).await.unwrap();
    let saved = get(h.as_ref(), id).await.unwrap().value;
    assert_eq!(saved["status"], "fail");
    let verdict = h.fetch(&format!("run-{id}-v")).await.unwrap().unwrap();
    assert_eq!(verdict.body["word"], "fail");
    assert_eq!(verdict.body["steps"], run["steps"]);
}
