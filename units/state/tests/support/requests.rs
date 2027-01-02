//! Play the builder and tester contract examples through the projector.
use super::*;

fn built(name: &str) -> Value {
    example("evt.builder.built.v2", name)
}

fn seat(result: &Value) -> Value {
    let mut v = example("evt.bridge.seat.v1", "idle");
    let b = &result["body"];
    if b["notify_parts"]["kind"] == "worker" {
        v["body"]["binding"] = example("evt.bridge.seat.v1", "bound")["body"]["binding"].clone();
        v["body"]["binding"]["host"] = json!("host-a");
        v["body"]["binding"]["number"] = json!(1);
        if b["notify_parts"]["role"] != "impl" {
            v["body"]["role"] = json!("reviewer");
        }
    } else {
        v["body"]["role"] = json!("designer");
    }
    if b["notify"].is_string() {
        v["body"]["seat"] = json!({"kind":"control","name":b["notify"]});
        v["body"].as_object_mut().unwrap().remove("task");
    } else {
        v["body"]["seat"] = b["notify_parts"].clone();
        v["body"]["task"] = json!({"repo": b["repo"],"issue":b["notify_parts"]["issue"]});
    }
    v
}

fn retry(result: &Value) -> Value {
    let mut v = example("evt.builder.not_run.v1", "ready-worker");
    v["env"]["about"] = result["env"]["about"].clone();
    for field in ["repo", "notify", "notify_parts", "purpose", "head"] {
        if let Some(value) = result["body"].get(field) {
            v["body"][field] = value.clone();
        } else {
            v["body"].as_object_mut().unwrap().remove(field);
        }
    }
    v
}

#[tokio::test]
async fn handoff_retry_and_verdict_replay_after_a_gap_and_interrupted_write() {
    let worker = "seat.worker.impl.demo.7";
    let task = "task.demo.7";
    let pass = built("ready-worker");
    let test = test_retry(&pass);
    let verdict = example("evt.tester.verdict.v1", "ready-worker");
    let mut wrong = verdict.clone();
    wrong["env"]["about"]["ask"] = pass["body"]["id"].clone();
    let events = [seat(&pass), retry(&pass), pass, test, wrong, verdict];
    let (_, c) = context();
    let p = Projector::default();
    let mut snapshots = Vec::new();
    for (i, v) in events.iter().enumerate() {
        apply(&p, &c, v.clone(), i as u64 + 1).await;
        let wait = get(&c, worker).await["waits"].clone();
        let state = get(&c, task).await["state"].clone();
        match i {
            1 => {
                assert_eq!(wait["build_id"], events[1]["body"]["id"]);
                assert_eq!(state["for"], "build");
            }
            2 => {
                assert_eq!(
                    wait,
                    json!({"on":"test","result":"running","since":events[2]["env"]["time"],"ask":"ask-ready-worker"})
                );
                assert_eq!(state["for"], "test");
            }
            3 | 4 => {
                assert_eq!(wait["result"], "not-run");
                assert_eq!(wait["run_id"], events[3]["body"]["id"]);
                assert_eq!(state["for"], "test");
            }
            _ => {
                assert!(wait.is_null());
                assert_eq!(state["name"], "QUEUED");
            }
        }
        snapshots.push(picture(&c).await);
    }
    let (bus, c) = context();
    for i in [0, 1, 3, 4, 2, 2] {
        apply(&Projector::default(), &c, events[i].clone(), i as u64 + 1).await;
    }
    assert_eq!(picture(&c).await, snapshots[4]);
    bus.cut("doc.state.task.demo.7", 0);
    assert!(matches!(
        Projector::default()
            .handle(&c, &msg(events[5].clone(), 6))
            .await,
        Handled::Stuck(_)
    ));
    apply(&Projector::default(), &c, events[5].clone(), 6).await;
    assert_eq!(picture(&c).await, snapshots[5]);
}

const IMPL: &str = "doc.state.seat.worker.impl.demo.7";

fn merged() -> [Value; 2] {
    [
        example("evt.builder.built.v4", "ready-merged"),
        example("evt.tester.verdict.v2", "ready-merged"),
    ]
}

/// The verdict with another value in each field that has to match the build.
fn mismatches(verdict: &Value) -> Vec<Value> {
    let other = json!("3".repeat(40));
    let fields = ["build", "head", "base_sha", "tree"];
    let wrong = fields.map(|field| {
        let mut v = verdict.clone();
        v["body"][field] = other.clone();
        match field {
            "build" => v["body"][field] = json!("20261220-020100-ab0009"),
            // The envelope agrees, so only the build can refute it.
            "head" => v["env"]["about"][field] = other.clone(),
            _ => {}
        }
        v
    });
    wrong.into()
}

#[tokio::test]
async fn only_the_verdict_of_the_merged_ready_ends_its_wait_also_after_a_replay() {
    let [pass, verdict] = merged();
    let mut failed = verdict.clone();
    failed["body"]["status"] = json!("fail");
    failed["body"]["word"] = json!("fail");
    for last in [&verdict, &failed] {
        let mut events = vec![seat(&pass), pass.clone()];
        events.extend(mismatches(&verdict));
        events.push(last.clone());
        // It compares the live picture with a restart and a replay at each step.
        let states = replay_steps(&events).await;
        let (end, waiting) = states[1..].split_last().unwrap();
        for (n, state) in waiting.iter().enumerate() {
            assert_eq!(state[IMPL]["waits"]["on"], "test", "{n}");
            assert_eq!(state[IMPL]["waits"]["result"], "running", "{n}");
        }
        assert!(end[IMPL]["waits"].is_null());
        assert_eq!(end["doc.state.task.demo.7"]["state"]["name"], "QUEUED");
    }
}

#[tokio::test]
async fn a_verdict_counts_only_once_its_build_is_seen() {
    let [pass, verdict] = merged();
    let stop = test_retry(&pass);
    for stopped in [false, true] {
        let mut early = vec![seat(&pass)];
        early.extend(stopped.then(|| stop.clone()));
        let first = early.len();
        let open = if stopped { "not-run" } else { "running" };

        // Only verdicts of another checkout came before the build.
        let mut events = early.clone();
        events.extend(mismatches(&verdict));
        let built = events.len();
        events.extend([pass.clone(), verdict.clone()]);
        let states = replay_steps(&events).await;
        for state in &states[first..built] {
            assert_eq!(state[IMPL]["waits"]["result"] == "not-run", stopped);
        }
        assert_eq!(states[built][IMPL]["waits"]["result"], open);
        assert!(states[built + 1][IMPL]["waits"].is_null());

        // The right one came before it, and is used when the build comes.
        let mut events = early;
        events.extend([verdict.clone(), pass.clone()]);
        let states = replay_steps(&events).await;
        let waits = &states[first][IMPL]["waits"];
        assert_eq!(waits["result"] == "not-run", stopped, "{waits}");
        let end = &states[first + 1];
        assert!(end[IMPL]["waits"].is_null(), "{}", end[IMPL]["waits"]);
        assert_eq!(end["doc.state.task.demo.7"]["state"]["name"], "QUEUED");
    }
}

#[tokio::test]
async fn an_early_verdict_counts_after_the_build_that_an_ask_waits_for() {
    let [pass, verdict] = merged();
    // The ask waits for a build again, or for the test of an older build.
    let stopped = retry(&pass);
    let mut older = pass.clone();
    older["body"]["id"] = json!("20261220-010000-ab0008");
    let mut fresh = pass.clone();
    fresh["body"]["replaces"] = older["body"]["id"].clone();
    for (before, build, on) in [(stopped, pass, "build"), (older, fresh, "test")] {
        let mut early = vec![seat(&build), before];
        early.extend(mismatches(&verdict));
        for right in [false, true] {
            let mut events = early.clone();
            events.extend(right.then(|| verdict.clone()));
            let built = events.len();
            events.extend([build.clone(), verdict.clone()]);
            let states = replay_steps(&events).await;
            for state in &states[1..built] {
                assert_eq!(state[IMPL]["waits"]["on"], on);
            }
            let waits = &states[built][IMPL]["waits"];
            assert_eq!(waits.is_null(), right, "{on}: {waits}");
            if !right {
                assert_eq!(waits["on"], "test");
                assert_eq!(waits["result"], "running");
            }
            let end = &states[built + 1];
            assert!(end[IMPL]["waits"].is_null(), "{on}");
            assert_eq!(end["doc.state.task.demo.7"]["state"]["name"], "QUEUED");
        }
    }
}

#[tokio::test]
async fn the_build_of_an_ended_ask_opens_no_wait_after_an_early_verdict() {
    let [pass, verdict] = merged();
    let [start, _] = assign_turn_seven();
    for early in mismatches(&verdict).into_iter().skip(1).chain([verdict]) {
        let events = [seat(&pass), early, start.clone(), pass.clone()];
        let states = replay_steps(&events).await;
        assert!(states[3][IMPL]["waits"].is_null());
    }
}

#[tokio::test]
async fn a_verdict_of_the_head_alone_ends_its_wait_and_not_that_of_a_merged_ready() {
    let alone = example("evt.builder.built.v4", "ready-head-alone");
    let mut with_tree = alone.clone();
    with_tree["body"]["tree"] = json!("2".repeat(40));
    let [pass, _] = merged();
    for (pass, ends) in [(alone, true), (with_tree, true), (pass, false)] {
        let mut verdict = example("evt.tester.verdict.v2", "ready-head-alone");
        verdict["env"]["about"] = pass["env"]["about"].clone();
        verdict["body"]["build"] = pass["body"]["id"].clone();
        let states = replay_steps(&[seat(&pass), pass, verdict]).await;
        assert_eq!(states[1][IMPL]["waits"]["result"], "running");
        let waits = &states[2][IMPL]["waits"];
        assert_eq!(waits.is_null(), ends, "{waits}");
    }
}

#[tokio::test]
async fn same_task_asks_survive_other_seats_late_failures_and_gates() {
    let (_, c) = context();
    let p = Projector::default();
    let worker = "seat.worker.impl.demo.7";
    let topic = "seat.topic.designer.demo.7";
    let first = built("ready-failed");
    let mut next = first.clone();
    next["env"]["about"]["ask"] = json!("second");
    let mut other = built("iterate-topic");
    other["env"]["about"]["ask"] = json!("second");
    let mut bridge = seat(&other);
    bridge["body"]["state"] = json!("waiting");
    // Deliberately reuse the work ID. Only the original ask and seat count.
    for (i, v) in [
        seat(&first),
        retry(&first),
        retry(&next),
        retry(&other),
        bridge,
        built("gate"),
    ]
    .into_iter()
    .enumerate()
    {
        apply(&p, &c, v, i as u64 + 1).await;
    }
    assert_eq!(get(&c, worker).await["waits"]["ask"], "second");
    apply(&p, &c, next.clone(), 7).await;
    assert_eq!(get(&c, worker).await["waits"]["ask"], "ask-ready-failed");
    let mut fresh = retry(&next);
    fresh["body"]["replaces"] = next["body"]["id"].clone();
    fresh["body"]["id"] = json!("20261220-110000-ab1111");
    next["body"]["replaces"] = fresh["body"]["replaces"].clone();
    next["body"]["id"] = json!("20261220-111000-ab2222");
    apply(&p, &c, fresh, 8).await;
    apply(&Projector::default(), &c, first, 9).await;
    assert_eq!(get(&c, worker).await["waits"]["ask"], "second");
    apply(&Projector::default(), &c, next, 10).await;
    assert!(get(&c, worker).await.get("waits").is_none());
    assert_eq!(get(&c, topic).await["waits"]["on"], "build");
    assert_eq!(get(&c, "task.demo.7").await["state"]["for"], "build");
    apply(&Projector::default(), &c, other, 11).await;
    assert_eq!(get(&c, topic).await["waits"]["on"], "seat");
    assert_eq!(get(&c, "task.demo.7").await["state"]["for"], "test");
}

#[tokio::test]
async fn colliding_written_workers_and_legacy_control_replay_independently() {
    let (_, c) = context();
    let p = Projector::default();
    let a = built("iterate-review-final-x");
    let mut b = built("custom-final-review-x");
    let mut control = example("evt.builder.built.v1", "ready-pass-asked");
    for v in [&mut b, &mut control] {
        v["env"]["about"]["ask"] = a["env"]["about"]["ask"].clone();
    }
    let parts = |v: &Value| {
        serde_json::from_value::<hgl_ai_kit::hub::Seat>(v["body"]["notify_parts"].clone()).unwrap()
    };
    assert_eq!(parts(&a).written(), parts(&b).written());
    for (i, v) in [
        seat(&a),
        seat(&b),
        seat(&control),
        retry(&a),
        retry(&b),
        retry(&control),
        a,
    ]
    .into_iter()
    .enumerate()
    {
        apply(&p, &c, v, i as u64 + 1).await;
    }
    let first = "seat.worker.review.final-x.7";
    let second = "seat.worker.review-final.x.7";
    let old = "seat.control.seat-a";
    assert_eq!(get(&c, first).await["waits"]["on"], "test");
    assert_eq!(get(&c, second).await["waits"]["on"], "build");
    apply(&Projector::default(), &c, b, 8).await;
    assert_eq!(get(&c, second).await["waits"]["on"], "test");
    assert_eq!(get(&c, old).await["waits"]["on"], "build");
    apply(&Projector::default(), &c, control, 9).await;
    assert_eq!(get(&c, old).await["waits"]["result"], "running");
}

#[tokio::test]
async fn ambiguous_results_are_refused_before_projection() {
    let (_, c) = context();
    let p = Projector::default();
    let pass = built("ready-worker");
    apply(&p, &c, seat(&pass), 1).await;
    apply(&p, &c, retry(&pass), 2).await;
    let before = picture(&c).await;
    let mut both = retry(&pass);
    both["body"]["notify"] = json!("seat-a");
    let mut wrong = pass.clone();
    wrong["body"]["notify_parts"]["issue"] = json!(8);
    let mut missing = pass.clone();
    missing["env"]["about"]
        .as_object_mut()
        .unwrap()
        .remove("ask");
    let mut spoof = pass;
    spoof["env"]["sender"] = json!("bridge.host-a");
    for v in [both, wrong, missing, spoof] {
        assert!(matches!(
            p.handle(&c, &msg(v, 3)).await,
            Handled::Refused(_)
        ));
    }
    assert_eq!(picture(&c).await, before);
}

#[tokio::test]
async fn only_the_admitted_custom_test_answer_ends_the_handoff() {
    for matching in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        let mut build = built("iterate-topic");
        let [mut taken, start, end] = worker_turn("test", "tester");
        build["body"]["notify_parts"] = start["body"]["seat"].clone();
        build["env"]["about"]["issue"] = json!(12);
        taken["env"]["about"]["ask"] = if matching {
            build["env"]["about"]["ask"].clone()
        } else {
            json!("other")
        };
        let key = "seat.worker.impl.demo.12";
        apply(&p, &c, seat(&build), 1).await;
        apply(&p, &c, build, 2).await;
        apply(&p, &c, taken, 3).await;
        assert_eq!(get(&c, key).await["waits"]["on"], "test");
        apply(&Projector::default(), &c, start, 4).await;
        apply(&Projector::default(), &c, end, 5).await;
        assert_eq!(get(&c, key).await.get("waits").is_none(), matching);
        assert_eq!(
            get(&c, "task.demo.12").await.get("waits").is_none(),
            matching
        );
    }
}

#[tokio::test]
async fn helper_done_and_another_report_cannot_answer_the_requester() {
    for matching in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        let [mut taken, start, end] = worker_turn("report", "seat-d");
        let mut asked = example("evt.roles.asked.v1", "debug-run");
        asked["env"].as_object_mut().unwrap().remove("seat");
        asked["env"]["seat_parts"] = start["body"]["seat"].clone();
        let mut done = example("evt.roles.done.v2", "debug");
        done["body"]["ask"] = json!("event-1");
        done["env"]["about"]["ask"] = json!("event-1");
        taken["env"]["about"]["ask"] = if matching {
            json!("event-1")
        } else {
            json!("other")
        };
        apply(&p, &c, asked, 1).await;
        apply(&p, &c, done, 2).await;
        assert_eq!(get(&c, "task.demo.12").await["state"]["detail"], "report");
        apply(&p, &c, taken, 3).await;
        apply(&Projector::default(), &c, start, 4).await;
        apply(&Projector::default(), &c, end, 5).await;
        assert_eq!(
            get(&c, "task.demo.12").await.get("waits").is_none(),
            matching
        );
    }
}

#[tokio::test]
async fn late_verdict_cannot_end_a_fresh_handoff() {
    let (_, c) = context();
    let p = Projector::default();
    let old = built("ready-worker");
    let mut fresh = old.clone();
    fresh["body"]["replaces"] = old["body"]["id"].clone();
    fresh["body"]["id"] = json!("20261220-020500-ab0001");
    let verdict = example("evt.tester.verdict.v1", "ready-worker");
    let mut latest = verdict.clone();
    latest["body"]["build"] = fresh["body"]["id"].clone();
    let key = "seat.worker.impl.demo.7";
    for (i, v) in [seat(&old), old.clone(), fresh, verdict]
        .into_iter()
        .enumerate()
    {
        apply(&p, &c, v, i as u64 + 1).await;
    }
    assert_eq!(get(&c, key).await["waits"]["result"], "running");
    apply(&Projector::default(), &c, latest, 5).await;
    apply(&Projector::default(), &c, old, 6).await;
    assert!(get(&c, key).await.get("waits").is_none());
    assert_eq!(get(&c, "task.demo.7").await["state"]["name"], "QUEUED");
}

#[tokio::test]
async fn a_control_retry_is_scoped_to_the_task_even_with_identical_ask_and_work_ids() {
    let (_, c) = context();
    let p = Projector::default();
    let mut failed = built("ready-failed");
    failed["body"]
        .as_object_mut()
        .unwrap()
        .remove("notify_parts");
    failed["body"]["notify"] = json!("seat-a");
    let mut other = failed.clone();
    other["env"]["about"]["issue"] = json!(8);
    let key = "seat.control.seat-a";
    for (i, v) in [seat(&failed), retry(&failed), retry(&other), other]
        .into_iter()
        .enumerate()
    {
        apply(&p, &c, v, i as u64 + 1).await;
    }
    assert_eq!(get(&c, key).await["waits"]["on"], "build");
    assert_eq!(get(&c, "task.demo.7").await["state"]["for"], "build");
    assert_eq!(get(&c, "task.demo.8").await["state"]["name"], "QUEUED");
    apply(&Projector::default(), &c, failed, 5).await;
    assert!(get(&c, key).await.get("waits").is_none());
    let timeline = get(&c, "timeline.demo.7").await;
    assert_eq!(
        timeline["rows"][1]["summary"],
        "fail ask-ready-failed control.seat-a"
    );
}

#[tokio::test]
async fn an_old_index_cannot_replay_a_conflicting_target_into_a_retry() {
    let (_, c) = context();
    let p = Projector::default();
    let mut bad = retry(&built("ready-worker"));
    apply(&p, &c, seat(&bad), 1).await;
    let before = picture(&c).await;
    bad["body"]["issue"] = json!(8);
    c.hub
        .doc_create(
            "doc.state.event.00000000000000000002",
            json!({"message":msg(bad, 2).to_json()}),
        )
        .await
        .unwrap();
    apply(&Projector::default(), &c, seat(&built("ready-worker")), 1).await;
    assert_eq!(picture(&c).await, before);
}

#[tokio::test]
async fn gate_summary_issue_identifies_only_the_pr_on_both_result_paths() {
    let request = example("req.builder.run.v2", "gate-task");
    for task in [true, false] {
        for major in [1, 2] {
            let (_, c) = context();
            let mut pass = example("evt.builder.built.v1", "gate-task");
            pass["env"]["v"] = json!(major);
            pass["env"]["about"] = request["env"]["about"].clone();
            pass["env"]["about"]["ask"] = request["env"]["id"].clone();
            pass["body"]["issue"] = request["body"]["issue"].clone();
            if !task {
                pass["env"]["about"]
                    .as_object_mut()
                    .unwrap()
                    .remove("issue");
            }
            let mut stopped = example("evt.builder.not_run.v1", "ended");
            stopped["env"]["about"] = pass["env"]["about"].clone();
            for k in ["issue", "repo", "head", "base_sha"] {
                stopped["body"][k] = pass["body"][k].clone();
            }
            let p = Projector::default();
            apply(&p, &c, stopped.clone(), 1).await;
            let pr = get(&c, "pr.demo.34").await;
            assert_eq!(pr["waits"]["on"], "gate");
            assert_eq!(pr.get("task").is_some(), task);
            if task {
                assert_eq!(pr["task"]["issue"], 12);
                assert_eq!(get(&c, "task.demo.12").await["state"]["for"], "build");
            }
            apply(&p, &c, pass.clone(), 2).await;
            assert!(get(&c, "pr.demo.34").await.get("waits").is_none());
            assert!(
                c.hub
                    .doc_get("doc.state.task.demo.34")
                    .await
                    .unwrap()
                    .is_none()
            );
            let before = picture(&c).await;
            apply(&Projector::default(), &c, pass, 2).await;
            assert_eq!(before, picture(&c).await);
            stopped["body"]["issue"] = json!(12);
            assert!(matches!(
                p.handle(&c, &msg(stopped, 3)).await,
                Handled::Refused(_)
            ));
        }
    }
}

#[tokio::test]
async fn a_delayed_not_run_cannot_reopen_a_judged_ask_but_fresh_can() {
    let (_, c) = context();
    let p = Projector::default();
    let failed = built("ready-failed");
    let mut delayed = retry(&failed);
    delayed["body"]["id"] = json!("20261220-070100-ab0005");
    delayed["body"]["started_at"] = json!("20261220T070100Z");
    let key = "seat.worker.impl.demo.7";
    apply(&p, &c, seat(&failed), 1).await;
    apply(&p, &c, failed.clone(), 2).await;
    for handler in [&p, &Projector::default()] {
        apply(handler, &c, delayed.clone(), 3).await;
        assert!(get(&c, key).await.get("waits").is_none());
        assert_eq!(get(&c, "task.demo.7").await["state"]["name"], "QUEUED");
    }
    let mut fresh = retry(&failed);
    fresh["body"]["replaces"] = failed["body"]["id"].clone();
    apply(&Projector::default(), &c, fresh.clone(), 4).await;
    delayed["body"]["id"] = json!("20261220-070200-ab0006");
    apply(&Projector::default(), &c, delayed, 5).await;
    assert_eq!(get(&c, key).await["waits"]["build_id"], fresh["body"]["id"]);
}

fn test_retry(pass: &Value) -> Value {
    let mut test = example("evt.tester.not_run.v1", "custom-topic");
    test["env"]["about"] = pass["env"]["about"].clone();
    test["body"]["notify_parts"] = pass["body"]["notify_parts"].clone();
    test["body"]["kind"] = json!("release");
    test["body"]["build"] = pass["body"]["id"].clone();
    test
}

#[tokio::test]
async fn fresh_replaces_the_source_but_verdict_names_the_handed_off_build() {
    let key = "seat.worker.impl.demo.7";
    for retried in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        let mut reused = built("ready-worker");
        let mut fresh = reused.clone();
        let source = json!("20261220-010000-ab0001");
        reused["body"]["reused"] = json!({"from":source,"host":"build-a","how":"pass"});
        fresh["body"]["replaces"] = source;
        fresh["body"]["id"] = json!("20261220-030000-ab0002");
        let mut verdict = example("evt.tester.verdict.v1", "ready-worker");
        apply(&p, &c, seat(&reused), 1).await;
        apply(&p, &c, reused.clone(), 2).await;
        if retried {
            apply(&p, &c, test_retry(&reused), 3).await;
            assert_eq!(get(&c, key).await["waits"]["result"], "not-run");
        }
        apply(&Projector::default(), &c, fresh.clone(), 4).await;
        apply(&Projector::default(), &c, verdict.clone(), 5).await;
        let mut missing = test_retry(&reused);
        missing["body"].as_object_mut().unwrap().remove("build");
        apply(&Projector::default(), &c, missing, 6).await;
        assert_eq!(get(&c, key).await["waits"]["result"], "running");
        assert!(
            get(&c, "task.demo.7").await["state"]
                .get("detail")
                .is_none()
        );
        verdict["body"]["build"] = fresh["body"]["id"].clone();
        apply(&Projector::default(), &c, verdict, 7).await;
        apply(&Projector::default(), &c, test_retry(&fresh), 8).await;
        assert!(get(&c, key).await.get("waits").is_none());
        assert_eq!(get(&c, "task.demo.7").await["state"]["name"], "QUEUED");
    }
}

fn named_tests(ask: &str) -> Value {
    let mut build = built("iterate-topic");
    build["body"]["notify_parts"] = json!({"kind":"worker","repo":"demo","issue":12,"role":"impl"});
    build["env"]["about"]["issue"] = json!(12);
    build["env"]["about"]["ask"] = json!(ask);
    build
}

#[tokio::test]
async fn one_admission_cannot_settle_a_later_handoff_even_if_first_seen_at_end() {
    let key = "seat.worker.impl.demo.12";
    for end_only in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        let first = named_tests("named");
        let fresh = fresh_named(&first);
        let [mut taken, start, end] = worker_turn("test", "tester");
        taken["env"]["about"]["ask"] = json!("named");
        apply(&p, &c, seat(&first), 1).await;
        apply(&p, &c, first, 2).await;
        apply(&p, &c, taken, 3).await;
        apply(&p, &c, if end_only { end.clone() } else { start }, 4).await;
        assert!(get(&c, key).await.get("waits").is_none());
        apply(&p, &c, fresh, 5).await;
        assert_eq!(get(&c, key).await["waits"]["result"], "running");
        apply(&Projector::default(), &c, end.clone(), 6).await;
        assert_eq!(get(&c, key).await["waits"]["ask"], "named");
        assert_eq!(get(&c, "task.demo.12").await["state"]["for"], "test");
        let before = picture(&c).await;
        apply(&Projector::default(), &c, end, 6).await;
        assert_eq!(before, picture(&c).await);
    }
}

#[tokio::test]
async fn admission_ask_must_agree_across_turn_and_delivery_evidence() {
    for notice in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        let [taken, mut start, mut end] = worker_turn("test", "tester");
        let first = named_tests("first");
        let mut second = named_tests("second");
        second["body"]["id"] = json!("20261220-100100-ab0004");
        apply(&p, &c, seat(&first), 1).await;
        apply(&p, &c, first, 2).await;
        apply(&p, &c, second, 3).await;
        if notice {
            apply(&p, &c, taken.clone(), 4).await;
        }
        start["env"]["about"]["ask"] = json!("first");
        apply(&p, &c, start, 5).await;
        let before = picture(&c).await;
        let mut conflict = taken;
        conflict["env"]["about"]["ask"] = json!("second");
        let mut row = end.clone();
        row["body"]["notes"][0]["ask"] = json!("second");
        end["env"]["about"]["ask"] = json!("second");
        for bad in [end, row, conflict] {
            assert!(matches!(
                Projector::default().handle(&c, &msg(bad, 6)).await,
                Handled::Refused(_)
            ));
            assert_eq!(before, picture(&c).await);
        }
        assert_eq!(
            get(&c, "seat.worker.impl.demo.12").await["waits"]["ask"],
            "second"
        );
    }
}

#[tokio::test]
async fn release_retry_verdict_can_precede_the_not_run_it_retried() {
    let pass = built("ready-worker");
    let original = example("evt.tester.verdict.v1", "ready-worker");
    let mut delayed = test_retry(&pass);
    delayed["body"]["replaces"] = original["body"]["id"].clone();
    // Tester again omits both retry_of and replaces from the verdict.
    let mut again = original.clone();
    again["body"]["id"] = json!("20261220-110200-cd0009");
    let key = "seat.worker.impl.demo.7";
    for order in [[&again, &delayed], [&delayed, &again]] {
        let (_, c) = context();
        let p = Projector::default();
        apply(&p, &c, seat(&pass), 1).await;
        apply(&p, &c, pass.clone(), 2).await;
        apply(&p, &c, original.clone(), 3).await;
        apply(&p, &c, order[0].clone(), 4).await;
        apply(&Projector::default(), &c, order[1].clone(), 5).await;
        assert!(get(&c, key).await.get("waits").is_none());
        assert_eq!(get(&c, "task.demo.7").await["state"]["name"], "QUEUED");
        let before = picture(&c).await;
        apply(&Projector::default(), &c, order[1].clone(), 5).await;
        assert_eq!(picture(&c).await, before);

        // Neither a restatement of A nor another build's verdict can
        // displace C. Only fresh work replacing C may reopen the wait.
        let mut other = original.clone();
        other["body"]["id"] = json!("20261220-110300-cd0010");
        other["body"]["build"] = json!("20261220-110300-ab0011");
        apply(&p, &c, original.clone(), 6).await;
        apply(&p, &c, other, 7).await;
        let mut fresh = test_retry(&pass);
        fresh["body"]["id"] = json!("20261220-110400-cd0012");
        fresh["body"]["replaces"] = again["body"]["id"].clone();
        apply(&Projector::default(), &c, fresh.clone(), 8).await;
        apply(&Projector::default(), &c, delayed.clone(), 9).await;
        assert_eq!(get(&c, key).await["waits"]["run_id"], fresh["body"]["id"]);
        assert_eq!(get(&c, "task.demo.7").await["state"]["for"], "test");
    }
}

#[tokio::test]
async fn end_can_supply_the_first_ask_for_an_admitted_test() {
    for replacement in [false, true] {
        let (_, c) = context();
        let p = Projector::default();
        let build = named_tests("named");
        let [_, start, mut end] = worker_turn("test", "tester");
        end["env"]["about"]["ask"] = json!("named");
        let key = "seat.worker.impl.demo.12";
        apply(&p, &c, seat(&build), 1).await;
        apply(&p, &c, build.clone(), 2).await;
        apply(&p, &c, start, 3).await;
        assert_eq!(get(&c, key).await["waits"]["ask"], "named");
        if replacement {
            apply(&p, &c, fresh_named(&build), 4).await;
        }
        apply(&Projector::default(), &c, end.clone(), 5).await;
        assert_eq!(get(&c, key).await.get("waits").is_some(), replacement);
        assert_eq!(
            get(&c, "task.demo.12").await.get("waits").is_some(),
            replacement
        );
        let before = picture(&c).await;
        apply(&Projector::default(), &c, end, 5).await;
        assert_eq!(picture(&c).await, before);
    }
}

fn fresh_named(build: &Value) -> Value {
    let mut fresh = build.clone();
    fresh["body"]["replaces"] = build["body"]["id"].clone();
    fresh["body"]["id"] = json!("20261220-090100-ab0003");
    fresh
}

#[tokio::test]
async fn delayed_first_admission_needs_the_replacement_build_after_fresh() {
    let key = "seat.worker.impl.demo.12";
    for evidence in ["old", "missing", "wrong-ask", "wrong-seat", "fresh"] {
        let (_, c) = context();
        let p = Projector::default();
        let old = named_tests("named");
        let fresh = fresh_named(&old);
        let mut run = example("evt.tester.run.v1", "custom-started");
        let mut ended = example("evt.tester.run.v1", "custom-ended");
        for event in [&mut run, &mut ended] {
            event["env"]["about"] = old["env"]["about"].clone();
            event["body"]["task"] = json!({"repo":"demo","issue":12});
            event["body"]["kind"] = json!("named");
        }
        run["body"]["asker"] = old["body"]["notify_parts"].clone();
        run["body"]["build"] = fresh["body"]["id"].clone();
        match evidence {
            "old" => run["body"]["build"] = old["body"]["id"].clone(),
            "wrong-ask" => run["env"]["about"]["ask"] = json!("other"),
            "wrong-seat" => run["body"]["asker"]["role"] = json!("debug"),
            _ => {}
        }
        let [_, mut start, mut end] = worker_turn("test", "tester");
        for turn in [&mut start, &mut end] {
            turn["body"]["notes"][0]["id"] =
                json!(format!("test-{}", run["body"]["run"].as_str().unwrap()));
            turn["env"]["about"]["ask"] = json!("named");
        }
        apply(&p, &c, seat(&old), 1).await;
        apply(&p, &c, old, 2).await;
        let place = if evidence == "old" { 3 } else { 6 };
        apply(&p, &c, fresh, 5).await;
        if evidence != "missing" {
            apply(&Projector::default(), &c, run, place).await;
            apply(&Projector::default(), &c, ended, place + 1).await;
        }
        apply(&Projector::default(), &c, start, 8).await;
        apply(&Projector::default(), &c, end.clone(), 9).await;
        for doc in [key, "task.demo.12"] {
            assert_eq!(
                get(&c, doc).await.get("waits").is_none(),
                evidence == "fresh",
                "{evidence} {doc}"
            );
        }
        let before = picture(&c).await;
        apply(&Projector::default(), &c, end, 9).await;
        assert_eq!(before, picture(&c).await);
    }
}

#[tokio::test]
async fn report_can_be_first_admitted_or_correlated_at_turn_end() {
    for (started, matching) in [(false, false), (false, true), (true, false), (true, true)] {
        let (_, c) = context();
        let [_, start, mut end] = worker_turn("report", "seat-d");
        let mut asked = example("evt.roles.asked.v1", "debug-run");
        asked["env"].as_object_mut().unwrap().remove("seat");
        asked["env"]["seat_parts"] = end["body"]["seat"].clone();
        end["env"]["about"]["ask"] = json!(if matching { "event-1" } else { "other" });
        apply(&Projector::default(), &c, asked, 1).await;
        assert_eq!(get(&c, "task.demo.12").await["state"]["detail"], "report");
        if started {
            apply(&Projector::default(), &c, start, 2).await;
            assert_eq!(get(&c, "task.demo.12").await["state"]["name"], "CODING");
        }
        apply(&Projector::default(), &c, end.clone(), 3).await;
        assert_eq!(
            get(&c, "task.demo.12").await.get("waits").is_none(),
            matching
        );
        let before = picture(&c).await;
        apply(&Projector::default(), &c, end, 3).await;
        assert_eq!(before, picture(&c).await);
    }
}

#[tokio::test]
async fn fresh_test_not_run_survives_its_predecessors_late_verdict() {
    let pass = built("ready-worker");
    let a = example("evt.tester.verdict.v1", "ready-worker");
    let mut b = a.clone();
    b["body"]["id"] = json!("20261220-110000-cd0007");
    b["body"]["replaces"] = a["body"]["id"].clone();
    let mut stopped = test_retry(&pass);
    stopped["body"]["replaces"] = b["body"]["id"].clone();
    let mut next = b.clone();
    next["body"]["id"] = json!("20261220-110030-cd0011");
    next["body"]["replaces"] = b["body"]["id"].clone();
    let mut after_next = stopped.clone();
    after_next["body"]["replaces"] = next["body"]["id"].clone();
    let key = "seat.worker.impl.demo.7";
    for order in [
        &[&stopped, &b][..],
        &[&b, &stopped],
        &[&after_next, &next, &b],
    ] {
        let (_, c) = context();
        let p = Projector::default();
        apply(&p, &c, seat(&pass), 1).await;
        apply(&p, &c, pass.clone(), 2).await;
        apply(&p, &c, a.clone(), 3).await;
        // The same predecessor on a different build cannot claim the link.
        let mut wrong = stopped.clone();
        wrong["body"]["build"] = json!("20261220-110300-ab0011");
        wrong["body"]["id"] = json!("20261220-110300-cd0010");
        apply(&p, &c, wrong, 4).await;
        for (i, event) in order.iter().enumerate() {
            assert!(get(&c, key).await.get("waits").is_none());
            apply(&p, &c, (*event).clone(), 5 + i as u64).await;
        }
        let wait = &get(&c, key).await["waits"];
        assert_eq!(wait["run_id"], stopped["body"]["id"]);
        assert_eq!(wait["since"], stopped["env"]["time"]);
        assert_eq!(wait["reason"], stopped["body"]["reason"]);
        let task = get(&c, "task.demo.7").await;
        assert_eq!(task["state"]["for"], "test");
        assert_eq!(task["state"]["detail"], stopped["body"]["reason"]);
        let before = picture(&c).await;
        apply(&Projector::default(), &c, order[0].clone(), 5).await;
        assert_eq!(picture(&c).await, before);

        let mut again = a.clone();
        again["body"]["id"] = json!("20261220-110400-cd0012");
        apply(&Projector::default(), &c, again, 8).await;
        apply(&Projector::default(), &c, stopped.clone(), 9).await;
        assert!(get(&c, key).await.get("waits").is_none());
        assert_eq!(get(&c, "task.demo.7").await["state"]["name"], "QUEUED");
    }
}

#[tokio::test]
async fn replay_excludes_helper_correlations_refused_live() {
    let ask = example("evt.roles.asked.v1", "debug-run");
    let anchor = seat(&named_tests("named"));
    for mut bad in [ask.clone(), example("evt.roles.done.v2", "debug")] {
        let (_, c) = context();
        let p = Projector::default();
        apply(&p, &c, anchor.clone(), 1).await;
        let before = picture(&c).await;
        bad["env"]["about"]["ask"] = json!("different-ask");
        let message = msg(bad, 2);
        assert!(matches!(p.handle(&c, &message).await, Handled::Refused(_)));
        c.hub
            .doc_create(
                "doc.state.event.00000000000000000002",
                json!({"message":message.to_json()}),
            )
            .await
            .unwrap();
        apply(&Projector::default(), &c, anchor.clone(), 1).await;
        assert_eq!(picture(&c).await, before);

        let mut valid = ask.clone();
        valid["env"]["about"]["ask"] = json!("event-3");
        apply(&Projector::default(), &c, valid, 3).await;
        assert_eq!(get(&c, "task.demo.12").await["state"]["detail"], "report");
    }
}

#[tokio::test]
async fn release_wait_follows_replacements_in_every_publication_order() {
    let pass = built("ready-worker");
    let a = example("evt.tester.verdict.v1", "ready-worker");
    let key = "seat.worker.impl.demo.7";
    // After A, either fresh B judges and fresh C stops, or B stops
    // and again C judges or stops without naming B. All three records
    // can be saved before any of their results reach EVT.
    for (again, settled) in [(true, false), (true, true), (false, false)] {
        let mut b = if again { test_retry(&pass) } else { a.clone() };
        b["body"]["id"] = json!("20261220-110000-cd0007");
        b["body"]["replaces"] = a["body"]["id"].clone();
        let mut last = if settled {
            a.clone()
        } else {
            test_retry(&pass)
        };
        last["body"]["id"] = json!("20261220-110100-cd0008");
        if !settled {
            last["body"]["reason"] = json!("last attempt stopped");
        }
        if !again {
            last["body"]["replaces"] = b["body"]["id"].clone();
        }
        let events = [&a, &b, &last];
        for order in [
            [2, 0, 1],
            [2, 1, 0],
            [1, 2, 0],
            [1, 0, 2],
            [0, 2, 1],
            [0, 1, 2],
        ] {
            let (_, c) = context();
            let p = Projector::default();
            apply(&p, &c, seat(&pass), 1).await;
            apply(&p, &c, pass.clone(), 2).await;
            for (i, index) in order.into_iter().enumerate() {
                apply(&p, &c, events[index].clone(), 3 + i as u64).await;
                if !settled && (order == [2, 1, 0] || (!again && order[0] == 2)) {
                    assert_eq!(
                        get(&c, key).await["waits"]["run_id"],
                        last["body"]["id"],
                        "{order:?} at {i}"
                    );
                    assert_eq!(
                        get(&c, "task.demo.7").await["state"]["detail"],
                        last["body"]["reason"]
                    );
                }
                if settled && order[0] == 2 {
                    assert!(
                        get(&c, key).await.get("waits").is_none(),
                        "{order:?} at {i}"
                    );
                    assert_eq!(get(&c, "task.demo.7").await["state"]["name"], "QUEUED");
                }
            }
            let seat = get(&c, key).await;
            let task = get(&c, "task.demo.7").await;
            if settled {
                assert!(seat.get("waits").is_none(), "{order:?}");
                assert_eq!(task["state"]["name"], "QUEUED", "{order:?}");
            } else {
                assert_eq!(seat["waits"]["run_id"], last["body"]["id"], "{order:?}");
                assert_eq!(seat["waits"]["reason"], last["body"]["reason"], "{order:?}");
                assert_eq!(task["state"]["for"], "test", "{order:?}");
                assert_eq!(task["state"]["detail"], last["body"]["reason"]);
            }
            let before = picture(&c).await;
            apply(&Projector::default(), &c, events[order[2]].clone(), 5).await;
            assert_eq!(before, picture(&c).await, "{order:?}");
            if settled {
                // C still owns the verdict. Fresh against C can reopen it.
                let mut fresh = test_retry(&pass);
                fresh["body"]["id"] = json!("20261220-110200-cd0009");
                fresh["body"]["replaces"] = last["body"]["id"].clone();
                apply(&Projector::default(), &c, fresh.clone(), 6).await;
                assert_eq!(get(&c, key).await["waits"]["run_id"], fresh["body"]["id"]);
            }
        }
    }
}

#[path = "topic_admission.rs"]
mod topic_admission;

fn release_start(stop: &Value) -> Value {
    let mut start = example("evt.tester.run.v1", "gate-release-started");
    start["env"]["about"] = stop["env"]["about"].clone();
    let b = &mut start["body"];
    b.as_object_mut().unwrap().remove("by");
    b["asker"] = stop["body"]["notify_parts"].clone();
    b["build"] = stop["body"]["build"].clone();
    b["task"] = json!({"repo":"demo","issue":7});
    b["run"] = stop["body"]["id"].clone();
    start
}

#[tokio::test]
async fn delayed_unlinked_stop_cannot_displace_a_later_fresh_attempt() {
    let pass = built("ready-worker");
    let mut prior = test_retry(&pass);
    prior["body"]["reason"] = json!("first attempt");
    let verdict = example("evt.tester.verdict.v1", "ready-worker");
    let mut fresh = test_retry(&pass);
    fresh["body"]["id"] = json!("20261220-110400-cd0011");
    fresh["body"]["replaces"] = verdict["body"]["id"].clone();
    for starts in [true, false] {
        let mut events = vec![seat(&pass), pass.clone()];
        if starts {
            // Both stamps are identical. The run starts order the attempts.
            events.push(release_start(&prior));
        } else {
            prior["body"]["started_at"] = json!("20261220T110000Z");
        }
        events.push(verdict.clone());
        if starts {
            events.push(release_start(&fresh));
        }
        events.extend([fresh.clone(), prior.clone()]);
        let (_, c) = context();
        let p = Projector::default();
        for (i, e) in events.iter().enumerate() {
            apply(&p, &c, e.clone(), i as u64 + 1).await;
        }
        let seat = get(&c, "seat.worker.impl.demo.7").await;
        assert_eq!(seat["waits"]["run_id"], fresh["body"]["id"]);
        assert_eq!(
            get(&c, "task.demo.7").await["state"]["detail"],
            fresh["body"]["reason"]
        );
        let before = picture(&c).await;
        apply(&Projector::default(), &c, events[0].clone(), 1).await;
        assert_eq!(picture(&c).await, before);
    }
}

async fn check_release_prefix(events: &[Value], retry: Option<&Value>) {
    let (_, c) = context();
    let p = Projector::default();
    for (i, event) in events.iter().enumerate() {
        apply(&p, &c, event.clone(), i as u64 + 1).await;
    }
    let seat = get(&c, "seat.worker.impl.demo.7").await;
    let task = get(&c, "task.demo.7").await;
    if let Some(stop) = retry {
        assert_eq!(seat["waits"]["run_id"], stop["body"]["id"]);
        assert_eq!(seat["waits"]["reason"], stop["body"]["reason"]);
        assert_eq!(task["state"]["for"], "test");
        assert_eq!(task["state"]["detail"], stop["body"]["reason"]);
    } else {
        assert!(seat.get("waits").is_none());
        assert_eq!(task["state"]["name"], "QUEUED");
    }
    let before = picture(&c).await;
    apply(&Projector::default(), &c, events[0].clone(), 1).await;
    assert_eq!(picture(&c).await, before);

    let (_, repaired) = context();
    for (i, event) in events.iter().enumerate().rev() {
        apply(
            &Projector::default(),
            &repaired,
            event.clone(),
            i as u64 + 1,
        )
        .await;
    }
    assert_eq!(picture(&repaired).await, before);
}

#[tokio::test]
async fn recovered_older_start_cannot_displace_the_stopped_retry() {
    let pass = built("ready-worker");
    let a = example("evt.tester.verdict.v1", "ready-worker");
    let mut b = test_retry(&pass);
    b["body"]["replaces"] = a["body"]["id"].clone();
    let mut c = test_retry(&pass);
    c["body"]["id"] = json!("20261220-110200-cd0009");
    c["body"]["started_at"] = json!("20261220T110200Z");
    c["env"]["time"] = json!("20261220T110210Z");
    b["env"]["time"] = json!("20261220T110220Z");
    c["body"]["reason"] = json!("retry stopped");
    // B's start publication failed. Recovery publishes both B events
    // only after C has already started and stopped on the same tester.
    let mut events = vec![
        seat(&pass),
        pass,
        release_start(&c),
        c.clone(),
        release_start(&b),
        b,
    ];
    check_release_prefix(&events, Some(&c)).await;
    events.push(a);
    check_release_prefix(&events, Some(&c)).await;
}

#[tokio::test]
async fn newer_verdict_settles_the_stop_while_its_predecessor_is_missing() {
    let pass = built("ready-worker");
    let a = example("evt.tester.verdict.v1", "ready-worker");
    let mut b = test_retry(&pass);
    b["body"]["replaces"] = a["body"]["id"].clone();
    let mut c = a.clone();
    c["body"]["id"] = json!("20261220-110200-cd0009");
    c["body"]["started_at"] = json!("20261220T110200Z");
    c["env"]["time"] = json!("20261220T110210Z");
    let mut events = vec![
        seat(&pass),
        pass.clone(),
        release_start(&b),
        release_start(&c),
        b.clone(),
        c,
    ];
    check_release_prefix(&events, None).await;
    events.push(a.clone());
    check_release_prefix(&events, None).await;

    // Conversely, if B replaces a missing intermediate verdict, the
    // original A is older even when its start appears after B's.
    b["body"]["replaces"] = json!("20261220-110000-cd0007");
    let older = [
        seat(&pass),
        pass,
        release_start(&b),
        release_start(&a),
        b.clone(),
        a,
    ];
    check_release_prefix(&older, Some(&b)).await;
}

/// Verdict A, B that replaces it and was not run, and C that retries B.
fn retried_release(pass: &Value, settled: bool) -> [Value; 3] {
    let a = example("evt.tester.verdict.v1", "ready-worker");
    let mut b = test_retry(pass);
    b["body"]["id"] = json!("20261220-110000-cd0007");
    b["body"]["replaces"] = a["body"]["id"].clone();
    let mut c = if settled { a.clone() } else { test_retry(pass) };
    c["body"]["id"] = json!("20261220-110100-cd0008");
    c["body"]["replaces"] = a["body"]["id"].clone();
    c["body"]["retry_of"] = b["body"]["id"].clone();
    // The link alone orders the two: by this stamp C would be the older.
    c["body"]["started_at"] = json!("20261220T100000Z");
    if !settled {
        c["body"]["reason"] = json!("the retry stopped");
    }
    [a, b, c]
}

const ORDERS: [[usize; 3]; 6] = [
    [0, 1, 2],
    [0, 2, 1],
    [1, 0, 2],
    [1, 2, 0],
    [2, 0, 1],
    [2, 1, 0],
];

#[tokio::test]
async fn a_retry_takes_the_place_of_the_attempt_it_names_in_every_order() {
    let pass = built("ready-worker");
    let key = "seat.worker.impl.demo.7";
    for settled in [true, false] {
        let events = retried_release(&pass, settled);
        let last = &events[2]["body"];
        for order in ORDERS {
            let (_, c) = context();
            let p = Projector::default();
            apply(&p, &c, seat(&pass), 1).await;
            apply(&p, &c, pass.clone(), 2).await;
            let mut retried = false;
            for (seq, i) in (3..).zip(order) {
                apply(&p, &c, events[i].clone(), seq).await;
                retried |= i == 2;
                if !retried {
                    continue;
                }
                let waits = get(&c, key).await["waits"].clone();
                let state = get(&c, "task.demo.7").await["state"].clone();
                if settled {
                    assert!(waits.is_null(), "{order:?} at {i}");
                    assert_eq!(state["name"], "QUEUED", "{order:?} at {i}");
                } else {
                    assert_eq!(waits["run_id"], last["id"], "{order:?} at {i}");
                    assert_eq!(state["detail"], last["reason"], "{order:?} at {i}");
                }
            }
            let before = picture(&c).await;
            let again = events[order[2]].clone();
            apply(&Projector::default(), &c, again, 5).await;
            assert_eq!(picture(&c).await, before, "{order:?}");

            // A retry of the retry, whose verdict ends the wait for good.
            let mut next = events[0].clone();
            next["body"]["id"] = json!("20261220-110200-cd0009");
            next["body"]["replaces"] = last["replaces"].clone();
            next["body"]["retry_of"] = last["id"].clone();
            apply(&p, &c, next.clone(), 6).await;
            for old in [&events[1], &events[2]] {
                assert!(get(&c, key).await.get("waits").is_none(), "{order:?}");
                apply(&p, &c, old.clone(), 7 + (old == &events[2]) as u64).await;
            }
            assert!(get(&c, key).await.get("waits").is_none(), "{order:?}");
            // It is the verdict in force: fresh work replaces it.
            let mut fresh = test_retry(&pass);
            fresh["body"]["id"] = json!("20261220-110300-cd0010");
            fresh["body"]["replaces"] = next["body"]["id"].clone();
            apply(&p, &c, fresh.clone(), 9).await;
            assert_eq!(get(&c, key).await["waits"]["run_id"], fresh["body"]["id"]);
        }
    }
}

#[tokio::test]
async fn a_result_with_the_same_replaces_and_no_retry_of_is_the_fresh_one_again() {
    let pass = built("ready-worker");
    let [a, b, mut c] = retried_release(&pass, false);
    c["body"].as_object_mut().unwrap().remove("retry_of");
    let (_, ctx) = context();
    let p = Projector::default();
    for (seq, v) in (1..).zip([seat(&pass), pass, a, b.clone(), c]) {
        apply(&p, &ctx, v, seq).await;
    }
    let waits = &get(&ctx, "seat.worker.impl.demo.7").await["waits"];
    assert_eq!(waits["run_id"], b["body"]["id"]);
}

#[tokio::test]
async fn a_retry_of_a_custom_test_stays_when_the_first_stop_comes_late() {
    let pass = built("ready-worker");
    let [_, mut b, mut c] = retried_release(&pass, false);
    for v in [&mut b, &mut c] {
        v["body"]["kind"] = json!("custom");
        v["body"].as_object_mut().unwrap().remove("replaces");
    }
    for order in [[&b, &c], [&c, &b]] {
        let (_, ctx) = context();
        let p = Projector::default();
        apply(&p, &ctx, seat(&pass), 1).await;
        for (seq, v) in (2..).zip(order) {
            apply(&p, &ctx, v.clone(), seq).await;
        }
        let waits = &get(&ctx, "seat.worker.impl.demo.7").await["waits"];
        assert_eq!(waits["run_id"], c["body"]["id"]);
        let task = get(&ctx, "task.demo.7").await;
        assert_eq!(task["state"]["detail"], c["body"]["reason"]);
    }
}

const REPLACED: &str = "20261218-172000-9c04ed";

/// A gate's test that was not run, and the verdict of its retry.
fn gate_results(push: &Value) -> [Value; 2] {
    let mut passed = example("evt.tester.verdict.v1", "retry");
    let mut stopped = example("evt.tester.not_run.v1", "retry");
    let b = stopped["body"].as_object_mut().unwrap();
    b.remove("notify_parts");
    b.remove("retry_of");
    for field in ["build", "kind", "purpose", "base_sha"] {
        stopped["body"][field] = passed["body"][field].clone();
    }
    stopped["body"]["id"] = passed["body"]["retry_of"].clone();
    for v in [&mut stopped, &mut passed] {
        v["env"]["about"] = push["env"]["about"].clone();
        v["body"]["repo"] = json!("demo");
        v["body"]["head"] = push["env"]["about"]["head"].clone();
        v["body"]["replaces"] = json!(REPLACED);
    }
    [stopped, passed]
}

#[tokio::test]
async fn a_cancelled_visits_late_handoff_does_not_mark_the_return_gate_not_run() {
    let (head, away) = ("a".repeat(40), "b".repeat(40));
    let mut push = forge_pr_at("synchronized", &head);
    push["body"]["push"] = json!(78);
    let [mut late, mut verdict] = gate_results(&push);
    for event in [&mut late, &mut verdict] {
        let body = event["body"].as_object_mut().unwrap();
        body.remove("replaces");
        body.remove("retry_of");
    }
    late["body"]["status"] = json!("not-run");
    late["body"]["reason"] = json!(format!("ended: replaced by {away}"));
    verdict["body"]["build"] = json!("20261220-110200-cd0009");

    let mut status = example("evt.lander.status.v1", "missing-gate");
    status["env"]["about"] = push["env"]["about"].clone();
    status["body"]["repo"] = json!("demo");
    status["body"]["pr"] = json!(18);
    status["body"]["head"] = json!(head);
    status["body"]["main"] = late["body"]["base_sha"].clone();
    status["body"]["summary"] = json!("missing: gate");
    status["body"]["lines"][4]["record"] = json!("linux-x86_64: test pending");
    let mut next = status.clone();
    next["body"]["lines"][4]["record"] = json!("macos-arm64: build pending");

    let (_, c) = context();
    let (_, replay) = context();
    let p = Projector::default();
    for (seq, event) in (1..).zip([
        forge_pr_at("opened", &head),
        ready_for(17, &head),
        status.clone(),
        forge_pr_at("synchronized", &away),
        push,
        status,
    ]) {
        apply(&p, &c, event.clone(), seq).await;
        apply(&Projector::default(), &replay, event, seq).await;
    }
    for (seq, event, detail) in [
        (7, &late, "linux-x86_64: test pending"),
        (8, &next, "macos-arm64: build pending"),
        (9, &verdict, "macos-arm64: build pending"),
    ] {
        apply(&p, &c, event.clone(), seq).await;
        let waits = &get(&c, "pr.demo.18").await["waits"];
        assert_eq!(waits["on"], "gate");
        assert_eq!(waits["detail"], detail);
        assert!(waits.get("platforms").is_none());
        apply(&Projector::default(), &replay, event.clone(), seq).await;
        assert_eq!(picture(&c).await, picture(&replay).await);
    }
    let timeline = get(&c, "timeline.demo.17").await;
    assert!(
        timeline["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| { row["place"] == 7 && row["kind"] == "evt.tester.not_run" })
    );

    let mut stopped = late;
    stopped["body"]["id"] = json!("20261220-110300-cd0010");
    stopped["body"]["build"] = verdict["body"]["build"].clone();
    stopped["body"]["reason"] = json!("ended by operator");
    apply(&p, &c, stopped.clone(), 10).await;
    let waits = &get(&c, "pr.demo.18").await["waits"];
    assert_eq!(waits["result"], "not-run");
    assert_eq!(waits["platforms"][0]["id"], stopped["body"]["id"]);
    assert_eq!(waits["platforms"][0]["reason"], stopped["body"]["reason"]);
    apply(&Projector::default(), &replay, stopped, 10).await;
    assert_eq!(picture(&c).await, picture(&replay).await);
}

#[tokio::test]
async fn a_late_stop_cannot_reopen_the_gate_that_its_retry_settled() {
    let push = forge_pr_at("synchronized", &"b".repeat(40));
    let [stopped, passed] = gate_results(&push);
    for order in [[&stopped, &passed], [&passed, &stopped]] {
        let (_, c) = context();
        let p = Projector::default();
        apply(&p, &c, ready_for(17, &"a".repeat(40)), 1).await;
        apply(&p, &c, push.clone(), 2).await;
        for (seq, v) in (3..).zip(order) {
            apply(&p, &c, v.clone(), seq).await;
            let waits = get(&c, "pr.demo.18").await.get("waits").is_some();
            assert_eq!(waits, seq == 3 && v == &stopped);
        }
        let replaced = &get(&c, "pr.demo.18").await["gate_replaced"];
        assert_eq!(*replaced, json!([REPLACED]));
        assert_eq!(get(&c, "task.demo.17").await["state"]["name"], "QUEUED");
        let before = picture(&c).await;
        apply(&Projector::default(), &c, order[1].clone(), 4).await;
        assert_eq!(picture(&c).await, before);
    }
}

/// A stop, its retry that stopped too, and the retry of that one: a third stop, or
/// the verdict `pass`. By their stamps the first is the newest.
fn chain(stop: &Value, pass: Option<&Value>) -> [Value; 3] {
    let id = |n: usize| json!(format!("20261220-11000{n}-cd000{n}"));
    [0, 1, 2].map(|n| {
        let last = pass.filter(|_| n == 2);
        let mut v = last.unwrap_or(stop).clone();
        let b = v["body"].as_object_mut().unwrap();
        b.remove("retry_of");
        b.insert("id".into(), id(n));
        b.insert(
            "started_at".into(),
            json!(format!("20261220T11000{}Z", 9 - n)),
        );
        if last.is_none() {
            b.insert("reason".into(), json!(format!("stop {n}")));
        }
        if n > 0 {
            b.insert("retry_of".into(), id(n - 1));
        }
        v
    })
}

async fn assert_replays(c: &Ctx, last: &Value, seq: u64) {
    let before = picture(c).await;
    apply(&Projector::default(), c, last.clone(), seq).await;
    assert_eq!(picture(c).await, before);
}

#[tokio::test]
async fn the_last_of_a_chain_of_retries_stands_at_its_seat_in_every_order() {
    let pass = built("ready-worker");
    let verdict = example("evt.tester.verdict.v1", "ready-worker");
    for (kind, replaces) in [("custom", false), ("release", false), ("release", true)] {
        let mut stop = test_retry(&pass);
        let mut judged = verdict.clone();
        for v in [&mut stop, &mut judged] {
            v["body"]["kind"] = json!(kind);
            if replaces {
                v["body"]["replaces"] = verdict["body"]["id"].clone();
            }
        }
        for settled in [false, true] {
            // The contract has no verdict of a custom test.
            if settled && kind == "custom" {
                continue;
            }
            let events = chain(&stop, settled.then_some(&judged));
            for order in ORDERS {
                let case = format!("{kind} {replaces} {settled} {order:?}");
                let (_, c) = context();
                let p = Projector::default();
                apply(&p, &c, seat(&pass), 1).await;
                if kind == "release" {
                    apply(&p, &c, pass.clone(), 2).await;
                }
                if replaces {
                    apply(&p, &c, verdict.clone(), 3).await;
                }
                for (seq, i) in (4..).zip(order) {
                    apply(&p, &c, events[i].clone(), seq).await;
                }
                let waits = &get(&c, "seat.worker.impl.demo.7").await["waits"];
                let state = &get(&c, "task.demo.7").await["state"];
                if settled {
                    assert!(waits.is_null(), "{case}: {waits}");
                    assert_eq!(state["name"], "QUEUED", "{case}");
                } else {
                    assert_eq!(waits["run_id"], events[2]["body"]["id"], "{case}");
                    assert_eq!(state["detail"], "stop 2", "{case}");
                }
                assert_replays(&c, &events[order[2]], 6).await;
            }
        }
    }
}

#[tokio::test]
async fn the_last_of_a_chain_of_retries_stands_at_its_change_in_every_order() {
    let push = forge_pr_at("synchronized", &"b".repeat(40));
    for gate in [true, false] {
        let [mut stop, mut judged] = gate_results(&push);
        if !gate {
            // With no pull request it is no gate fact: the task alone waits.
            for v in [&mut stop, &mut judged] {
                let about = v["env"]["about"].as_object_mut().unwrap();
                about.remove("pr");
                about.insert("issue".into(), json!(17));
            }
        }
        for settled in [false, true] {
            let events = chain(&stop, settled.then_some(&judged));
            for order in ORDERS {
                let case = format!("{gate} {settled} {order:?}");
                let (_, c) = context();
                let p = Projector::default();
                apply(&p, &c, ready_for(17, &"a".repeat(40)), 1).await;
                apply(&p, &c, push.clone(), 2).await;
                for (seq, i) in (3..).zip(order) {
                    apply(&p, &c, events[i].clone(), seq).await;
                }
                let waits = &get(&c, "pr.demo.18").await["waits"];
                let state = &get(&c, "task.demo.17").await["state"];
                if gate && !settled {
                    let platforms = waits["platforms"].as_array().unwrap();
                    assert_eq!(platforms.len(), 1, "{case}");
                    assert_eq!(platforms[0]["id"], events[2]["body"]["id"], "{case}");
                } else {
                    assert!(waits.is_null(), "{case}: {waits}");
                }
                if settled {
                    assert_eq!(state["name"], "QUEUED", "{case}");
                } else {
                    assert_eq!(state["detail"], "stop 2", "{case}");
                }
                assert_replays(&c, &events[order[2]], 5).await;
            }
        }
    }
}

#[tokio::test]
async fn a_fresh_stop_stands_once_the_verdict_that_it_replaces_retires_an_older_stop() {
    let pass = built("ready-worker");
    let [a, _, stopped] = retried_release(&pass, false);
    let mut judged = a.clone();
    judged["body"]["id"] = json!("20261220-110200-cd0009");
    judged["body"]["replaces"] = a["body"]["id"].clone();
    judged["body"]["retry_of"] = stopped["body"]["id"].clone();
    // On another tester, with no start: nothing but the links orders it.
    let mut fresh = test_retry(&pass);
    fresh["body"]["id"] = json!("20261220-110300-cd0010");
    fresh["body"]["host"] = json!("test-b");
    fresh["body"]["replaces"] = judged["body"]["id"].clone();
    for order in [[&stopped, &fresh, &judged], [&fresh, &stopped, &judged]] {
        let (_, c) = context();
        let p = Projector::default();
        apply(&p, &c, seat(&pass), 1).await;
        apply(&p, &c, pass.clone(), 2).await;
        apply(&p, &c, a.clone(), 3).await;
        for (seq, v) in (4..).zip(order) {
            apply(&p, &c, v.clone(), seq).await;
        }
        let waits = &get(&c, "seat.worker.impl.demo.7").await["waits"];
        assert_eq!(waits["run_id"], fresh["body"]["id"]);
        assert_replays(&c, &judged, 6).await;
    }
}

/// `v` as a run with this ID that names no other run.
fn unlinked(v: &Value, id: &str) -> Value {
    let mut v = v.clone();
    let b = v["body"].as_object_mut().unwrap();
    b.remove("retry_of");
    b.remove("replaces");
    b.insert("id".into(), json!(id));
    v
}

#[tokio::test]
async fn a_late_attempt_of_a_chain_does_not_undo_what_another_run_did_to_the_gate() {
    let push = forge_pr_at("synchronized", &"b".repeat(40));
    let [stop, judged] = gate_results(&push);
    let [b, c, d] = &chain(&stop, None);
    let [_, _, d_passed] = &chain(&stop, Some(&judged));
    let passed = &unlinked(&judged, "20261220-120000-ce0000");
    let other = &mut unlinked(&stop, "20261220-120100-ce0001");
    let other_passed = &mut unlinked(&judged, "20261220-120200-ce0002");
    for v in [&mut *other, &mut *other_passed] {
        v["body"]["build"] = json!("20261220-115900-ab0009");
    }
    let (other, other_passed) = (&*other, &*other_passed);
    let fresh = &mut unlinked(&stop, "20261220-120300-ce0003");
    fresh["body"]["replaces"] = d["body"]["id"].clone();
    let fresh = &*fresh;
    let cases: [(&[&Value], Option<&Value>); 10] = [
        (&[d, passed, b, c], None),
        (&[d, b, passed, c], None),
        (&[d, other, b, c], Some(other)),
        (&[d, b, other, c], Some(other)),
        (&[d_passed, other, b, c], Some(other)),
        // The chain took the slot of an older run, in any order.
        (&[other, b, d, c], Some(d)),
        (&[other, b, d_passed, c], None),
        // A pass of another build settles nothing of this one.
        (&[d, b, other_passed, c], Some(d)),
        // Fresh work for the last retry comes before that retry.
        (&[fresh, c, d], Some(fresh)),
        (&[c, fresh, d], Some(fresh)),
    ];
    for (n, (events, stands)) in cases.into_iter().enumerate() {
        let (_, ctx) = context();
        let p = Projector::default();
        apply(&p, &ctx, ready_for(17, &"a".repeat(40)), 1).await;
        apply(&p, &ctx, push.clone(), 2).await;
        let mut place = 2;
        for v in events {
            place += 1;
            apply(&p, &ctx, (*v).clone(), place).await;
        }
        let waits = &get(&ctx, "pr.demo.18").await["waits"];
        let ids: Vec<_> = waits["platforms"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|i| &i["id"])
            .collect();
        let expected: Vec<_> = stands.iter().map(|v| &v["body"]["id"]).collect();
        assert_eq!(ids, expected, "case {n}");
        let state = &get(&ctx, "task.demo.17").await["state"]["name"];
        let name = if stands.is_some() {
            "WAITING"
        } else {
            "QUEUED"
        };
        assert_eq!(state, name, "case {n}");
        assert_replays(&ctx, events[events.len() - 1], place).await;
    }
}

#[tokio::test]
async fn a_late_attempt_of_a_custom_test_does_not_move_its_retry_over_a_newer_stop() {
    let pass = built("ready-worker");
    let mut stop = test_retry(&pass);
    stop["body"]["kind"] = json!("custom");
    let [b, c, d] = &chain(&stop, None);
    let newer = &unlinked(&stop, "20261220-120000-ce0000");
    let cases: [&[&Value]; 3] = [&[c, newer, b], &[d, newer, b, c], &[d, b, newer, c]];
    for (n, events) in cases.into_iter().enumerate() {
        let (_, ctx) = context();
        let p = Projector::default();
        apply(&p, &ctx, seat(&pass), 1).await;
        let mut place = 1;
        for v in events {
            place += 1;
            apply(&p, &ctx, (*v).clone(), place).await;
        }
        let waits = &get(&ctx, "seat.worker.impl.demo.7").await["waits"];
        assert_eq!(waits["run_id"], newer["body"]["id"], "case {n}");
        assert_replays(&ctx, events[events.len() - 1], place).await;
    }
}

// A fails, B copies the failure, C replaces A and D copies C.
fn ready_copies() -> [Value; 4] {
    let a = built("ready-failed");
    let mut b = a.clone();
    b["env"]["about"]["ask"] = json!("second");
    b["body"]["id"] = json!("20261220-081000-ab0007");
    b["body"]["reused"] = json!({"from":a["body"]["id"],"host":"build-a","how":"attached"});
    let mut c = built("ready-worker");
    c["env"]["about"] = a["env"]["about"].clone();
    c["body"]["replaces"] = a["body"]["id"].clone();
    let mut d = built("ready-worker");
    d["env"]["about"] = b["env"]["about"].clone();
    d["body"]["id"] = json!("20261220-083000-ab0009");
    d["body"]["reused"] = json!({"from":c["body"]["id"],"host":"build-a","how":"pass"});
    [a, b, c, d]
}

#[tokio::test]
async fn fresh_also_hands_off_tests_for_the_second_ask_that_copied_the_failure() {
    let [a, b, c, d] = ready_copies();
    let stop = test_retry(&d);
    let mut first = example("evt.tester.verdict.v1", "ready-worker");
    first["env"]["about"] = c["env"]["about"].clone();
    let mut second = first.clone();
    second["env"]["about"] = d["env"]["about"].clone();
    second["body"]["build"] = d["body"]["id"].clone();
    second["body"]["id"] = json!("20261220-113000-cd0009");
    second["body"]["retry_of"] = stop["body"]["id"].clone();

    let states = replay_steps(&[seat(&a), a, b, c, d, stop.clone(), first, second]).await;
    let key = "doc.state.seat.worker.impl.demo.7";
    assert_eq!(states[4][key]["waits"]["ask"], "second");
    assert_eq!(states[4][key]["waits"]["result"], "running");
    assert_eq!(states[4][key]["waits"]["on"], "test");
    for snapshot in &states[5..=6] {
        let wait = &snapshot[key]["waits"];
        assert_eq!(wait["ask"], "second");
        assert_eq!(wait["run_id"], stop["body"]["id"]);
        assert_eq!(wait["reason"], stop["body"]["reason"]);
    }
    assert!(states[7][key].get("waits").is_none());
    assert_eq!(
        states[7]["doc.state.task.demo.7"]["state"]["name"],
        "QUEUED"
    );
}

#[tokio::test]
async fn a_late_source_recovers_the_copy_and_its_early_test_results() {
    let [a, b, c, d] = ready_copies();
    let stop = test_retry(&d);
    let mut first = example("evt.tester.verdict.v1", "ready-worker");
    first["env"]["about"] = c["env"]["about"].clone();
    let key = "doc.state.seat.worker.impl.demo.7";
    for stop_first in [false, true] {
        let mut events = vec![seat(&a), a.clone(), b.clone(), d.clone()];
        if stop_first {
            events.extend([stop.clone(), c.clone(), first.clone()]);
        } else {
            events.extend([c.clone(), first.clone(), stop.clone()]);
        }
        let states = replay_steps(&events).await;
        // Until C proves the replacement, an unrelated copy cannot reopen B.
        assert!(states[3][key].get("waits").is_none());
        if stop_first {
            assert!(states[4][key].get("waits").is_none());
            assert_eq!(states[5][key]["waits"]["run_id"], stop["body"]["id"]);
        } else {
            assert_eq!(states[5][key]["waits"]["ask"], "second");
            assert_eq!(states[5][key]["waits"]["result"], "running");
        }
        assert_eq!(states[6][key]["waits"]["run_id"], stop["body"]["id"]);
        assert_eq!(states[6][key]["waits"]["reason"], stop["body"]["reason"]);
        assert_eq!(states[6]["doc.state.task.demo.7"]["state"]["for"], "test");
    }
}

#[tokio::test]
async fn a_copy_of_a_replacement_for_other_work_cannot_reopen_an_ask() {
    let [a, b, mut c, d] = ready_copies();
    c["body"]["replaces"] = json!("20261220-080000-ab0005");
    let stop = test_retry(&d);
    let states = replay_steps(&[seat(&a), a, b, d, c, stop]).await;
    for state in &states[3..] {
        assert!(
            state["doc.state.seat.worker.impl.demo.7"]
                .get("waits")
                .is_none()
        );
        assert_eq!(state["doc.state.task.demo.7"]["state"]["name"], "QUEUED");
    }
}

#[tokio::test]
async fn a_copied_fresh_failure_advances_the_work_for_the_next_replacement() {
    let [a, b, mut e, f] = ready_copies();
    let mut c = a.clone();
    c["body"]["id"] = json!("20261220-081500-ab0010");
    c["body"]["replaces"] = a["body"]["id"].clone();
    let mut d = b.clone();
    d["body"]["id"] = json!("20261220-081600-ab0011");
    d["body"]["reused"]["from"] = c["body"]["id"].clone();
    e["body"]["replaces"] = c["body"]["id"].clone();
    let stop = test_retry(&f);
    let states = replay_steps(&[seat(&a), a, b, c, d, e, f, stop.clone()]).await;
    let key = "doc.state.seat.worker.impl.demo.7";
    assert!(states[4][key].get("waits").is_none());
    assert_eq!(states[6][key]["waits"]["ask"], "second");
    assert_eq!(states[7][key]["waits"]["run_id"], stop["body"]["id"]);
    assert_eq!(states[7][key]["waits"]["reason"], stop["body"]["reason"]);
}

#[tokio::test]
async fn either_worker_can_receive_the_copy_even_after_the_source_seat_clears() {
    for fresh_on_b in [false, true] {
        let [mut a, mut b, c, d] = ready_copies();
        // Give the worker receiving D task 8. Fresh on B still replaces A.
        let follower = if fresh_on_b { &mut a } else { &mut b };
        follower["env"]["about"]["issue"] = json!(8);
        follower["body"]["notify_parts"]["issue"] = json!(8);
        let (source, copy) = if fresh_on_b { (&b, &a) } else { (&a, &b) };
        let answer = |mut result: Value, ask: &Value| {
            result["env"]["about"] = ask["env"]["about"].clone();
            result["body"]["notify_parts"] = ask["body"]["notify_parts"].clone();
            result
        };
        let c = answer(c, source);
        let d = answer(d, copy);
        let stop = test_retry(&d);
        for clear in [false, true] {
            let mut events = vec![seat(&a), seat(&b), a.clone(), b.clone()];
            if clear {
                let mut cleared = seat(source);
                cleared["body"]["state"] = json!("cleared");
                cleared["body"]["pending"] = json!([]);
                events.push(cleared);
            }
            events.extend([c.clone(), d.clone(), stop.clone()]);
            let states = replay_steps(&events).await;
            let last = states.len() - 1;
            let key = "doc.state.seat.worker.impl.demo.8";
            assert_eq!(states[last - 1][key]["waits"]["result"], "running");
            let wait = &states[last][key]["waits"];
            assert_eq!(wait["ask"], copy["env"]["about"]["ask"]);
            assert_eq!(wait["run_id"], stop["body"]["id"]);
            assert_eq!(
                states[last]["doc.state.task.demo.8"]["state"]["for"],
                "test"
            );
            let original = &states[last]["doc.state.seat.worker.impl.demo.7"];
            if clear {
                assert_eq!(original["state"], "cleared");
                assert!(original.get("waits").is_none());
            } else {
                assert_eq!(original["waits"]["ask"], source["env"]["about"]["ask"]);
            }
        }
    }
}

/// The progress and the end of a build that the operator asked for.
fn operators_build(mut end: Value) -> [Value; 2] {
    let b = end["body"].as_object_mut().unwrap();
    b.remove("notify");
    let mut progress = example("evt.builder.progress.v1", "step-starts");
    progress["body"]["work"]["id"] = b["id"].clone();
    end["env"]["about"] = json!({"repo":"hgl-ai","issue":2448,"ask":"operator-ask"});
    progress["env"]["about"] = json!({"repo":"hgl-ai","issue":2448});
    [progress, end]
}

#[tokio::test]
async fn the_end_of_the_operators_own_build_ends_its_progress() {
    let key = "task.hgl-ai.2448";
    for end in [
        example("evt.builder.built.v1", "iterate-manual-ran"),
        built("iterate-manual-ran"),
        example("evt.builder.not_run.v1", "invalid-request"),
    ] {
        let [progress, end] = operators_build(end);
        for anew in [false, true] {
            let (_, c) = context();
            let p = Projector::default();
            apply(&p, &c, progress.clone(), 1).await;
            assert_eq!(get(&c, key).await["state"]["name"], "BUILDING");
            let fresh = Projector::default();
            let p = if anew { &fresh } else { &p };
            apply(p, &c, end.clone(), 2).await;
            let task = get(&c, key).await;
            assert_eq!(task["state"]["name"], "QUEUED", "{}", end["env"]["kind"]);
            assert!(task.get("progress").is_none());
            assert!(task.get("waits").is_none());
        }
    }
}

#[tokio::test]
async fn the_end_of_the_operators_own_build_keeps_the_wait_of_a_seat() {
    let failed = retry(&built("ready-worker"));
    for end in [
        built("iterate-manual-ran"),
        example("evt.builder.not_run.v1", "invalid-request"),
    ] {
        let (_, c) = context();
        let p = Projector::default();
        apply(&p, &c, seat(&built("ready-worker")), 1).await;
        apply(&p, &c, failed.clone(), 2).await;
        let worker = get(&c, "seat.worker.impl.demo.7").await["waits"].clone();
        let task = get(&c, "task.demo.7").await["open_waits"].clone();
        assert_eq!(worker["on"], "build");
        let [mut progress, mut end] = operators_build(end);
        for v in [&mut progress, &mut end] {
            v["env"]["about"]["repo"] = json!("demo");
            v["env"]["about"]["issue"] = json!(7);
        }
        progress["body"]["task"] = json!({"repo":"demo","issue":7});
        end["body"]["repo"] = json!("demo");
        apply(&p, &c, progress, 3).await;
        assert_eq!(get(&c, "task.demo.7").await["state"]["name"], "BUILDING");
        apply(&p, &c, end, 4).await;
        assert_eq!(get(&c, "seat.worker.impl.demo.7").await["waits"], worker);
        let row = get(&c, "task.demo.7").await;
        assert_eq!(row["state"]["for"], "build");
        assert_eq!(row["open_waits"][0]["detail"], task[0]["detail"]);
        assert_eq!(row["open_waits"].as_array().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn a_build_with_a_malformed_seat_is_still_refused() {
    let [progress, end] = operators_build(built("iterate-manual-ran"));
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, progress, 1).await;
    let before = picture(&c).await;
    let (mut null, mut named, mut control, mut unasked) =
        (end.clone(), end.clone(), end.clone(), end);
    null["body"]["notify"] = Value::Null;
    named["body"]["notify_parts"] = json!("seat-a");
    control["body"]["notify_parts"] = json!({"kind":"control","name":"seat-a"});
    unasked["body"]["notify_parts"] =
        json!({"kind":"worker","repo":"hgl-ai","issue":2448,"role":"impl"});
    unasked["env"]["about"]
        .as_object_mut()
        .unwrap()
        .remove("ask");
    for v in [null, named, control, unasked] {
        assert!(matches!(
            p.handle(&c, &msg(v, 2)).await,
            Handled::Refused(_)
        ));
    }
    assert_eq!(picture(&c).await, before);
}

/// The author's own build, or its planned test, that did not run.
fn author_stop(on: &str, work: &str, ask: &str) -> Value {
    let mut v = report_seven(on, work, ask);
    v["env"]["about"]["issue"] = json!(12);
    v["body"]["notify_parts"]["issue"] = json!(12);
    v["body"]["purpose"] = json!("iterate");
    v
}

/// The start and the end of the turn that the note on `work` began.
fn stop_turn(on: &str, work: &str, ask: Option<&str>) -> [Value; 2] {
    let from = if on == "test" { "tester" } else { "builder" };
    let [_, start, end] = worker_turn(on, from);
    [start, end].map(|mut v| {
        v["body"]["notes"][0]["id"] = json!(format!("{on}-{work}"));
        if let Some(ask) = ask {
            v["env"]["about"]["ask"] = json!(ask);
        }
        v
    })
}

const AUTHOR: [&str; 2] = ["seat.worker.impl.demo.12", "task.demo.12"];
const STOPPED: [&str; 2] = ["20261220-100000-ab0001", "20261220-100100-ab0002"];

#[tokio::test]
async fn the_admitted_note_of_an_authors_stopped_work_ends_its_wait() {
    for on in ["build", "test"] {
        // The turn may name no ask, and its end may be the first that is read.
        for (ask, end_only) in [(Some("one"), false), (None, false), (Some("one"), true)] {
            let (_, c) = context();
            let p = Projector::default();
            let stop = author_stop(on, STOPPED[0], "one");
            let [start, end] = stop_turn(on, STOPPED[0], ask);
            apply(&p, &c, seat(&stop), 1).await;
            apply(&p, &c, stop.clone(), 2).await;
            assert_eq!(get(&c, AUTHOR[0]).await["waits"]["result"], "not-run");
            assert_eq!(get(&c, AUTHOR[1]).await["state"]["for"], on);
            if !end_only {
                apply(&p, &c, start, 3).await;
                assert!(get(&c, AUTHOR[0]).await.get("waits").is_none(), "{on}");
            }
            apply(&p, &c, end.clone(), 4).await;
            for doc in AUTHOR {
                assert!(get(&c, doc).await.get("waits").is_none(), "{on} {doc}");
            }
            assert_replays(&c, &end, 4).await;
            // Its report again starts no wait.
            apply(&p, &c, stop, 5).await;
            for doc in AUTHOR {
                assert!(get(&c, doc).await.get("waits").is_none(), "{on} {doc}");
            }
        }
    }
}

#[tokio::test]
async fn the_note_of_earlier_stopped_work_leaves_the_newer_wait() {
    for on in ["build", "test"] {
        let key = if on == "test" { "run_id" } else { "build_id" };
        // Another attempt at the same ask, and a new ask.
        for newer in ["one", "two"] {
            let (_, c) = context();
            let p = Projector::default();
            let first = author_stop(on, STOPPED[0], "one");
            let second = author_stop(on, STOPPED[1], newer);
            let [start, end] = stop_turn(on, STOPPED[0], Some("one"));
            apply(&p, &c, seat(&first), 1).await;
            apply(&p, &c, first, 2).await;
            apply(&p, &c, second, 3).await;
            apply(&p, &c, start, 4).await;
            apply(&p, &c, end.clone(), 5).await;
            // Once more as a later event, and then the same delivery again.
            apply(&p, &c, end.clone(), 6).await;
            assert_replays(&c, &end, 6).await;
            let waits = &get(&c, AUTHOR[0]).await["waits"];
            assert_eq!(waits[key], STOPPED[1], "{on} {newer}");
            assert_eq!(get(&c, AUTHOR[1]).await["state"]["for"], on);

            let [mut start, mut end] = stop_turn(on, STOPPED[1], Some(newer));
            for v in [&mut start, &mut end] {
                v["env"]["id"] = json!(format!("second-{}", v["env"]["id"].as_str().unwrap()));
                v["body"]["id"] = json!("20261219T090000Z-host-a-impl-demo-12-1-2");
                v["body"]["notes"][0]["seq"] = json!(124);
            }
            start["body"]["note"]["seq"] = json!(124);
            end["body"]["trigger"][0]["seq"] = json!(124);
            apply(&p, &c, start, 7).await;
            apply(&p, &c, end, 8).await;
            for doc in AUTHOR {
                assert!(get(&c, doc).await.get("waits").is_none(), "{on} {doc}");
            }
        }
    }
}

async fn play(events: &[&Value]) -> Ctx {
    let (_, c) = context();
    let p = Projector::default();
    for (seq, v) in (1..).zip(events) {
        apply(&p, &c, (*v).clone(), seq).await;
    }
    assert_replays(&c, events[events.len() - 1], events.len() as u64).await;
    c
}

async fn assert_no_wait(c: &Ctx, case: &str) {
    for doc in AUTHOR {
        assert!(get(c, doc).await.get("waits").is_none(), "{case} {doc}");
    }
}

#[tokio::test]
async fn a_report_after_the_admission_of_its_note_starts_no_wait() {
    for on in ["build", "test"] {
        let stop = &author_stop(on, STOPPED[0], "one");
        let seat = &seat(stop);
        for ask in [Some("one"), None] {
            let [start, end] = &stop_turn(on, STOPPED[0], ask);
            for events in [
                vec![seat, start, stop, end],
                vec![seat, start, end, stop],
                vec![seat, start, end, stop, stop],
            ] {
                assert_no_wait(&play(&events).await, on).await;
            }
        }
        // The note of another ask says nothing of this one.
        let [start, end] = &stop_turn(on, STOPPED[0], Some("other"));
        let c = play(&[seat, start, end, stop]).await;
        assert_eq!(get(&c, AUTHOR[0]).await["waits"]["ask"], "one");
    }
}

#[tokio::test]
async fn a_late_report_with_its_note_admitted_ends_only_an_older_stop() {
    for on in ["build", "test"] {
        let key = if on == "test" { "run_id" } else { "build_id" };
        let mut old = author_stop(on, STOPPED[0], "one");
        let mut new = author_stop(on, STOPPED[1], "one");
        old["body"]["started_at"] = json!("20261220T100000Z");
        new["body"]["started_at"] = json!("20261220T100100Z");
        let seat = &seat(&old);
        // The clock of another host proves nothing. A link does.
        let mut elsewhere = new.clone();
        elsewhere["body"]["host"] = json!("host-ahead");
        let mut linked = elsewhere.clone();
        linked["body"]["retry_of"] = old["body"]["id"].clone();
        linked["body"]["started_at"] = json!("20261220T095900Z");
        for (shown, late, ends) in [
            (&new, &old, false),
            (&old, &new, true),
            (&old, &elsewhere, false),
            (&old, &linked, true),
        ] {
            let work = late["body"]["id"].as_str().unwrap();
            let [start, end] = &stop_turn(on, work, Some("one"));
            // No report of `late` and no start of it is known at the admission.
            let before = play(&[seat, shown, start, end]).await;
            let c = play(&[seat, shown, start, end, late]).await;
            for (c, ends) in [(before, false), (c, ends)] {
                if ends {
                    assert_no_wait(&c, on).await;
                } else {
                    let waits = &get(&c, AUTHOR[0]).await["waits"];
                    assert_eq!(waits[key], shown["body"]["id"], "{on}");
                    assert_eq!(get(&c, AUTHOR[1]).await["state"]["for"], on);
                }
            }
        }
    }
}

// A custom test has no verdict: the note of a retry that passed ends the wait.
#[tokio::test]
async fn the_note_of_a_retry_ends_the_wait_of_a_stopped_custom_test() {
    let stop = &author_stop("test", STOPPED[0], "one");
    let seat = &seat(stop);
    let [run, ended] = &["custom-started", "custom-ended"].map(|name| {
        let mut v = example("evt.tester.run.v1", name);
        v["env"]["about"] = stop["env"]["about"].clone();
        v["body"]["run"] = json!(STOPPED[1]);
        v["body"]["task"] = json!({"repo":"demo","issue":12});
        if name == "custom-started" {
            v["body"]["asker"] = stop["body"]["notify_parts"].clone();
            v["body"]["build"] = stop["body"]["build"].clone();
        }
        v
    });
    let [start, end] = &stop_turn("test", STOPPED[1], Some("one"));
    // Recovery can publish the stop late.
    for events in [
        [seat, stop, run, ended, start, end],
        [seat, run, stop, ended, start, end],
        [seat, run, ended, stop, start, end],
    ] {
        assert_no_wait(&play(&events).await, "retry").await;
    }
    // Two retries of one stopped run, and the other one stopped. The bridge ends
    // the ask by the result, so nothing waits for the one that stopped.
    let mut first = stop.clone();
    first["body"]["id"] = json!("20261220-095900-ab0000");
    let mut sibling = stop.clone();
    sibling["body"]["retry_of"] = first["body"]["id"].clone();
    for events in [
        [seat, &first, run, ended, &sibling, start, end],
        [seat, &first, &sibling, run, ended, start, end],
    ] {
        assert_no_wait(&play(&events).await, "sibling").await;
    }
    let mut fresh = stop.clone();
    fresh["body"]["replaces"] = json!(STOPPED[1]);
    let mut other = stop.clone();
    other["body"]["replaces"] = json!(REPLACED);
    for events in [
        // An older run can publish its start late too. It did not run.
        vec![seat, stop, run, start, end],
        vec![seat, run, stop, start, end],
        // An older run with a result, which the stopped one replaces, itself
        // or by a run between them that state has no report of.
        vec![seat, run, ended, &fresh, start, end],
        vec![seat, &fresh, run, ended, start, end],
        vec![seat, &other, run, ended, start, end],
    ] {
        let c = play(&events).await;
        assert_eq!(get(&c, AUTHOR[0]).await["waits"]["run_id"], STOPPED[0]);
    }
}
