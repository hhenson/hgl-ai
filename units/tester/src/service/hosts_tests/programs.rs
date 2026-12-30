use super::*;

async fn kept(two: &Two, suffix: &str) -> Message {
    let mut ask = two.example("req.tester.programs.v2", "stack-position.json");
    let mut build = two.example("doc.builder.build.v4", "compiled-kept.json");
    let id = format!("20261218-164114-{suffix}");
    ask["env"]["id"] = format!("programs-{suffix}").into();
    ask["body"]["build"] = id.clone().into();
    build["id"] = id.clone().into();
    build["asked"]["request"]["body"]["id"] = id.clone().into();
    let m = message(&ask);
    two.p.clock.set(m.env.time);
    two.p
        .connect("builder")
        .doc_create(&format!("{}{id}", lane::BUILDS), build)
        .await
        .unwrap();
    m
}

#[tokio::test(start_paused = true)]
async fn mixed_findings_and_unknown_name_never_write_a_gate() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[]);
    let m = kept(&two, "a70105").await;
    tester.check(&m).unwrap();
    let answer = tester
        .jobs
        .diagnose(h.as_ref(), &m, |_, _, _, _| async {
            Ok(BTreeMap::from([
                ("contract".into(), StepStatus::Pass),
                ("crate:lists".into(), StepStatus::Fail),
            ]))
        })
        .await
        .unwrap()
        .value
        .unwrap();
    let rows = &answer["programs"];
    assert_eq!(rows.as_array().unwrap().len(), 3);
    assert_eq!(rows[0], json!({"name":"contract","status":"passed"}));
    assert_eq!(rows[1], json!({"name":"crate:lists","status":"failed"}));
    assert_eq!(rows[2]["name"], "missing");
    assert_eq!(rows[2]["status"], "not_run");
    assert!(rows[2]["reason"].as_str().unwrap().contains("missing"));
    assert!(records(h.as_ref()).await.unwrap().is_empty());
    let events = two.p.hub.stored();
    assert_eq!(events.len(), 2);
    let start = events[0].decode().unwrap();
    let end = events[1].decode().unwrap();
    assert_eq!(start.env.kind, "evt.tester.run");
    assert_eq!(start.body["by"], "lander");
    assert_eq!(start.body["tests"], m.body["programs"]);
    assert_eq!(end.env.kind, "evt.tester.run");
    assert_eq!(end.body["run"], start.body["run"]);
    assert_eq!(
        end.body["counts"],
        json!({"passed":1,"failed":1,"skipped":1})
    );
    let replay = tester.request(&ctx(&h), &m).await;
    assert_eq!(replay.value.unwrap(), answer);
    assert_eq!(two.p.hub.stored().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn release_while_queued_and_wrong_generation_are_distinct() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[]);
    let mut m = kept(&two, "a70105").await;
    let place = tester.jobs.enter_run("gate", "demo", true);
    place.acquire(&Cancel::default()).await.unwrap();
    {
        let run = tester
            .jobs
            .diagnose(h.as_ref(), &m, |_, _, _, _| async { panic!("ran") });
        tokio::pin!(run);
        assert!(futures::poll!(&mut run).is_pending());
        let builder = two.p.connect("builder");
        let name = format!("{}20261218-164114-a70105", lane::BUILDS);
        let mut d = builder.doc_get(&name).await.unwrap().unwrap();
        d.value["reservation_ended"] = json!({"at":utc_stamp(m.env.time),"reason":"release"});
        builder
            .doc_update(&name, d.value, d.revision)
            .await
            .unwrap();
        drop(place);
        let answer = run.await.unwrap();
        assert_eq!(answer.state, State::Refused);
        assert_eq!(answer.value.unwrap()["kind"], "build_not_kept");
    }
    m.env.id.push_str("-old");
    m.body["stack"] = "older".into();
    let answer = tester.request(&ctx(&h), &m).await;
    assert!(answer.reason.unwrap().contains("generation"));
    assert!(answer.value.is_none());
}

#[tokio::test(start_paused = true)]
async fn a_restart_never_launches_an_interrupted_request_again() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[]);
    let m = kept(&two, "a70105").await;
    {
        let journal = h.doc_watch_all("doc.tester.programs.").await.unwrap();
        let run = tester
            .jobs
            .diagnose(h.as_ref(), &m, |_, _, _, progress| async move {
                progress.send_replace(BTreeMap::from([("contract".into(), StepStatus::Pass)]));
                std::future::pending().await
            });
        tokio::pin!(run);
        let saved = async {
            let checkpoint = journal
                .any(|row| {
                    std::future::ready(
                        row.as_ref().unwrap().value["completed"]["contract"] == "pass",
                    )
                })
                .await;
            assert!(checkpoint);
        };
        tokio::select! { () = saved => {}, _ = &mut run => panic!("ended early") }
    }
    let (_, restarted) = two.tester("test-a", linux(), &[]);
    let reply = restarted
        .jobs
        .diagnose(h.as_ref(), &m, |_, _, _, _| async { panic!("twice") })
        .await
        .unwrap()
        .value
        .unwrap();
    assert_eq!(reply["programs"][0]["status"], "passed");
    assert!(
        reply["programs"]
            .as_array()
            .unwrap()
            .iter()
            .skip(1)
            .all(|r| r["status"] == "not_run")
    );
}

#[tokio::test(start_paused = true)]
async fn two_members_can_use_two_places_together() {
    let two = Two::new();
    let dir = tempfile::tempdir().unwrap();
    let cfg = json!({"host":"test-a","root":dir.path(),"resources":{"slots":2}});
    let mut lane = Lane::new(serde_json::from_value(cfg).unwrap()).unwrap();
    lane.here = linux();
    let worker = Worker::new(lane);
    let h = two.p.hub.connect("tester.test-a");
    let a = kept(&two, "a70105").await;
    let b = kept(&two, "a70106").await;
    let both = &tokio::sync::Barrier::new(2);
    let first_id = &a.body["build"];
    let run = |build: Value, _, _, _| async move {
        both.wait().await;
        Ok(BTreeMap::from([(
            "contract".into(),
            if &build["id"] == first_id {
                StepStatus::Pass
            } else {
                StepStatus::Fail
            },
        )]))
    };
    let (first, second) = tokio::join!(worker.diagnose(&h, &a, run), worker.diagnose(&h, &b, run));
    assert_eq!(
        first.unwrap().value.unwrap()["programs"][0]["status"],
        "passed"
    );
    assert_eq!(
        second.unwrap().value.unwrap()["programs"][0]["status"],
        "failed"
    );
}

#[tokio::test(start_paused = true)]
async fn expired_or_missing_packs_have_no_program_results() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[]);
    let mut m = kept(&two, "a70105").await;
    two.p
        .clock
        .set(crate::parse_stamp("20261219T164000Z").unwrap());
    for id in ["20261218-164114-a70105", "20261218-164114-a70106"] {
        m.body["build"] = id.into();
        let reply = tester.request(&ctx(&h), &m).await;
        assert_eq!(reply.state, State::Refused);
        assert_eq!(
            reply.value.unwrap(),
            json!({"build":id,"kind":"build_not_kept"})
        );
    }
    assert!(two.p.hub.stored().is_empty());
}

#[tokio::test(start_paused = true)]
async fn end_stops_a_named_run_without_creating_a_gate_result() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[]);
    let m = kept(&two, "a70105").await;
    let (started, ready) = tokio::sync::oneshot::channel();
    let run = tester
        .jobs
        .diagnose(h.as_ref(), &m, |_, id, cancel, _| async move {
            started.send(id).unwrap();
            cancelled(&cancel).await;
            bail!("ended")
        });
    let stop = async {
        let id = ready.await.unwrap();
        let (request, ov) = overriding(&two, "end", &id);
        tester.jobs.way(h.clone(), &request, &ov).await.unwrap();
    };
    let (reply, ()) = tokio::join!(run, stop);
    let reply = reply.unwrap();
    assert_eq!(reply.state, State::Done);
    assert!(
        reply.value.unwrap()["programs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["status"] == "not_run")
    );
    assert!(records(h.as_ref()).await.unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_waiting_gate_gets_the_next_place_before_a_finding() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[]);
    let m = kept(&two, "a70105").await;
    let busy = tester.jobs.enter("busy");
    let cancel = Cancel::default();
    busy.acquire(&cancel).await.unwrap();
    let run = tester
        .jobs
        .diagnose(h.as_ref(), &m, |_, _, _, _| async { Ok(BTreeMap::new()) });
    tokio::pin!(run);
    assert!(futures::poll!(&mut run).is_pending());
    let gate = tester.jobs.enter_run("gate", "demo", true);
    drop(busy);
    assert!(futures::poll!(&mut run).is_pending());
    gate.acquire(&cancel).await.unwrap();
    drop(gate);
    assert_eq!(run.await.unwrap().state, State::Done);
}

#[tokio::test(start_paused = true)]
async fn only_a_scoped_lander_request_can_reach_the_pack() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[]);
    let m = kept(&two, "a70105").await;
    for programs in [
        json!([]),
        json!(["a", "a"]),
        json!([""]),
        json!((0..33).map(|i| format!("test{i}")).collect::<Vec<_>>()),
    ] {
        let mut bad = m.clone();
        bad.body["programs"] = programs;
        assert_eq!(tester.request(&ctx(&h), &bad).await.state, State::Refused);
    }
    let mut bad = m.clone();
    bad.body["tree"] = "a".repeat(40).into();
    assert!(
        tester
            .request(&ctx(&h), &bad)
            .await
            .reason
            .unwrap()
            .contains("tree")
    );
    let mut bad = m;
    bad.env.sender = "fixture-sender".into();
    let reply = tester.request(&ctx(&h), &bad).await;
    assert_eq!(reply.state, State::Refused);
    assert!(reply.reason.unwrap().contains("only the lander"));
    assert!(two.p.hub.stored().is_empty());
}
