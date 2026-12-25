//! A task-addressed note can reach a control inbox and run on its topic.
use super::*;

const CONTROL: &str = "seat.control.seat-a";
const TOPIC: &str = "seat.topic.seat-a.demo.12";
const TESTERS: [&str; 3] = ["tester", "tester.test-a", "tester.test-b"];

fn control_build(major: u64) -> Value {
    let mut build = if major == 1 {
        example("evt.builder.built.v1", "iterate-pass-named-tests")
    } else {
        built("iterate-topic")
    };
    build["body"]
        .as_object_mut()
        .unwrap()
        .remove("notify_parts");
    build["body"]["notify"] = json!("seat-a");
    build["body"]["repo"] = json!("demo");
    build["env"]["about"] = json!({"repo":"demo","issue":12,"ask":"pair"});
    build
}

fn topic() -> Value {
    json!({"kind":"topic","name":"seat-a","repo":"demo","issue":12})
}

fn response(build: &Value, asker: Value) -> [Value; 6] {
    let mut run = example("evt.tester.run.v1", "custom-started");
    let mut finished = example("evt.tester.run.v1", "custom-ended");
    for event in [&mut run, &mut finished] {
        event["env"]["about"] = build["env"]["about"].clone();
        event["body"]["task"] = json!({"repo":"demo","issue":12});
        event["body"]["kind"] = json!("named");
    }
    run["body"]["asker"] = asker;
    run["body"]["build"] = build["body"]["id"].clone();
    let note = format!("test-{}", run["body"]["run"].as_str().unwrap());
    let [take, notice, start, mut end] = topic_turn("test", "tester", &note);
    end["env"]["about"]["ask"] = build["env"]["about"]["ask"].clone();
    [run, finished, take, notice, start, end]
}

// The bridge notices carry the authenticated sender. A dotted service
// identity is no seat, so the turn's optional note sender is left out.
fn response_from(sender: &str, build: &Value, asker: Value) -> [Value; 6] {
    let mut events = response(build, asker);
    for event in &mut events[..2] {
        event["env"]["sender"] = json!(sender);
    }
    for event in &mut events[2..4] {
        event["body"]["sender"] = json!(sender);
    }
    if sender != "tester" {
        for turn in &mut events[4..] {
            let note = turn["body"]["notes"][0].as_object_mut().unwrap();
            note.remove("from");
        }
    }
    events
}

// Folded in reverse, a wait can end in the events known so far and not in all of
// them. The duration that it gave is withdrawn, and its document stays marked.
async fn current_picture(c: &Ctx) -> BTreeMap<String, Value> {
    let mut docs = picture(c).await;
    docs.retain(|key, doc| !key.starts_with("doc.state.usual.") || doc["withdrawn"] != true);
    docs
}

async fn check_reverse_repair(events: &[Value], expected: &Ctx, case: &str) {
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
    assert_eq!(
        current_picture(&repaired).await,
        current_picture(expected).await,
        "{case}"
    );
}

async fn check_control_still_waits(events: &[Value], case: &str) {
    let (_, c) = context();
    for (i, event) in events.iter().enumerate() {
        apply(&Projector::default(), &c, event.clone(), i as u64 + 1).await;
    }
    assert_eq!(get(&c, CONTROL).await["waits"]["ask"], "pair", "{case}");
    assert_eq!(
        get(&c, "task.demo.12").await["state"]["for"],
        "test",
        "{case}"
    );
    check_reverse_repair(events, &c, case).await;
}

fn topic_turn(kind: &str, from: &str, note: &str) -> [Value; 4] {
    let [mut take, mut start, mut end] = worker_turn(kind, from);
    take["body"]["seat"] = json!({"kind":"control","name":"seat-a"});
    take["body"]["note"] = json!(note);
    let mut notice = take.clone();
    notice["body"]["state"] = json!("ended");
    notice["body"]["end"] = json!("turn");
    notice["body"]["turn"] = start["body"]["id"].clone();
    for turn in [&mut start, &mut end] {
        turn["body"]["seat"] = topic();
        turn["body"]["role"] = json!("designer");
        turn["body"]["target"] = json!({"kind":"inbox"});
        turn["body"]["can_write"] = json!(false);
        turn["body"]["notes"][0]["id"] = json!(note);
        for field in ["note", "trigger", "start_head", "end_head", "forge_has"] {
            turn["body"].as_object_mut().unwrap().remove(field);
        }
        turn["env"].as_object_mut().unwrap().remove("seat");
        turn["env"].as_object_mut().unwrap().remove("role");
    }
    [take, notice, start, end]
}

#[tokio::test]
async fn topic_admission_settles_the_original_control_on_replay_and_gap_repair() {
    for sender in TESTERS {
        for major in [1, 2] {
            for fresh in [false, true] {
                let mut first = control_build(major);
                if sender != "tester" {
                    // The build ran on a host other than the test's.
                    first["env"]["sender"] = json!("builder.build-a");
                }
                let control = seat(&first);
                let mut events = vec![control.clone(), first.clone()];
                let current = if fresh {
                    let next = fresh_named(&first);
                    events.push(next.clone());
                    next
                } else {
                    first
                };
                let mut reply = response_from(sender, &current, control["body"]["seat"].clone());
                if !fresh {
                    reply[2]["env"]["about"]["ask"] = json!("pair");
                }
                events.extend(reply);
                let (_, c) = context();
                for (i, event) in events.iter().enumerate() {
                    apply(&Projector::default(), &c, event.clone(), i as u64 + 1).await;
                    if event["body"]["phase"] == "started" {
                        assert_eq!(get(&c, CONTROL).await.get("waits").is_some(), fresh);
                    }
                }
                for key in [CONTROL, TOPIC, "task.demo.12"] {
                    assert!(
                        get(&c, key).await.get("waits").is_none(),
                        "{sender} v{major} fresh={fresh} {key}"
                    );
                }
                let case = format!("{sender} v{major} fresh={fresh}");
                check_reverse_repair(&events, &c, &case).await;
            }
        }
    }
}

#[tokio::test]
async fn same_named_topic_and_control_do_not_answer_each_other() {
    for sender in TESTERS {
        for topic_asked in [false, true] {
            let build = control_build(2);
            let control = seat(&build);
            let mut older = build.clone();
            older["env"]["about"]["ask"] = json!("older");
            let mut typed = build.clone();
            typed["body"].as_object_mut().unwrap().remove("notify");
            typed["body"]["notify_parts"] = topic();
            let asker = if topic_asked {
                topic()
            } else {
                control["body"]["seat"].clone()
            };
            let reply = response_from(sender, &build, asker);
            let events = [control, older, build, typed].into_iter().chain(reply);
            let (_, c) = context();
            let p = Projector::default();
            for (i, event) in events.enumerate() {
                apply(&p, &c, event, i as u64 + 1).await;
            }
            assert_eq!(
                get(&c, CONTROL).await["waits"]["ask"],
                if topic_asked { "pair" } else { "older" }
            );
            assert_eq!(get(&c, TOPIC).await.get("waits").is_none(), topic_asked);
            assert_eq!(get(&c, "task.demo.12").await["state"]["for"], "test");
        }
    }
}

#[tokio::test]
async fn control_requires_the_exact_run_and_delivery_before_topic_admission() {
    for sender in ["tester", "tester.test-a"] {
        for case in [
            "late",
            "task",
            "other-topic",
            "name",
            "sender",
            "ask",
            "no-run-ask",
            "no-build",
            "no-ask",
            "no-run",
            "no-delivery",
            "moved",
        ] {
            let first = control_build(2);
            let control = seat(&first);
            let fresh = fresh_named(&first);
            let [
                mut run,
                mut finished,
                mut take,
                mut notice,
                mut start,
                mut end,
            ] = response_from(sender, &fresh, control["body"]["seat"].clone());
            match case {
                "late" => run["body"]["build"] = first["body"]["id"].clone(),
                "task" => {
                    for e in [&mut run, &mut finished] {
                        e["env"]["about"]["issue"] = json!(13);
                        e["body"]["task"]["issue"] = json!(13);
                    }
                }
                "other-topic" => {
                    for e in [&mut take, &mut notice, &mut start, &mut end] {
                        e["env"]["about"]["issue"] = json!(13);
                        e["body"]["task"]["issue"] = json!(13);
                        if e["body"]["seat"]["kind"] == "topic" {
                            e["body"]["seat"]["issue"] = json!(13);
                        }
                    }
                }
                "name" => run["body"]["asker"]["name"] = json!("seat-b"),
                "sender" => {
                    take["body"]["sender"] = json!("other");
                    notice["body"]["sender"] = json!("other");
                }
                "ask" => run["env"]["about"]["ask"] = json!("other"),
                "no-run-ask" => {
                    run["env"]["about"].as_object_mut().unwrap().remove("ask");
                }
                "no-build" => {
                    run["body"].as_object_mut().unwrap().remove("build");
                }
                "no-ask" => {
                    end["env"]["about"].as_object_mut().unwrap().remove("ask");
                }
                _ => {}
            }
            let mut events = vec![control, first, fresh];
            if case != "no-run" {
                events.extend([run, finished]);
            }
            if case == "moved" {
                let mut moved = take.clone();
                moved["body"]["seat"]["name"] = json!("seat-b");
                moved["body"]["state"] = json!("ended");
                moved["body"]["end"] = json!("move");
                moved["body"]["moved_to"] = take["body"]["seat"].clone();
                events.push(moved);
            }
            if case != "no-delivery" {
                events.extend([take, notice]);
            }
            events.extend([start, end]);
            check_control_still_waits(&events, &format!("{sender} {case}")).await;
        }
    }
}

#[tokio::test]
async fn foreign_and_malformed_tester_identities_cannot_settle_the_control() {
    let long = format!("tester.{}", "a".repeat(33));
    for sender in [
        "builder.test-a",
        "bridge.test-a",
        "testers.test-a",
        "tester-test-a",
        "tester.",
        "tester..test-a",
        "tester.-a",
        "tester.test_a",
        "tester.test-a.b",
        long.as_str(),
    ] {
        for on_run in [false, true] {
            let first = control_build(2);
            let control = seat(&first);
            let asker = control["body"]["seat"].clone();
            let mut reply = response_from("tester.test-a", &first, asker);
            if on_run {
                for event in &mut reply[..2] {
                    event["env"]["sender"] = json!(sender);
                }
            } else {
                for event in &mut reply[2..4] {
                    event["body"]["sender"] = json!(sender);
                }
            }
            let mut events = vec![control, first];
            events.extend(reply);
            check_control_still_waits(&events, &format!("{sender} on_run={on_run}")).await;
        }
    }
}

#[tokio::test]
async fn a_delayed_previous_build_on_another_test_host_keeps_the_control_waiting() {
    let first = control_build(2);
    let control = seat(&first);
    let fresh = fresh_named(&first);
    let asker = control["body"]["seat"].clone();
    let old = response_from("tester.test-a", &first, asker.clone());
    let mut new = response_from("tester.test-b", &fresh, asker);
    let run = "20261219-160000-0d0e10";
    let note = format!("test-{run}");
    let turn = "20261219T093000Z-host-a-topic-demo-12-1-2";
    for event in &mut new[..2] {
        event["body"]["run"] = json!(run);
    }
    for event in &mut new[2..4] {
        event["body"]["note"] = json!(note);
    }
    new[3]["body"]["turn"] = json!(turn);
    for event in &mut new[4..] {
        event["body"]["id"] = json!(turn);
        event["body"]["notes"][0]["id"] = json!(note);
        event["body"]["notes"][0]["seq"] = json!(115924);
    }
    let mut events = vec![control, first, fresh];
    events.extend(old);
    check_control_still_waits(&events, "previous build").await;
    events.extend(new);
    let (_, c) = context();
    for (i, event) in events.iter().enumerate() {
        apply(&Projector::default(), &c, event.clone(), i as u64 + 1).await;
    }
    for key in [CONTROL, TOPIC, "task.demo.12"] {
        assert!(get(&c, key).await.get("waits").is_none(), "{key}");
    }
    check_reverse_repair(&events, &c, "two test hosts").await;
}

fn report_turn(ask: &Value) -> [Value; 4] {
    let report: Value = serde_json::from_slice(include_bytes!(
        "../../../../contracts/roles/note.report.v1.examples/ok/debug.json"
    ))
    .unwrap();
    let env = &report["env"];
    assert_eq!(env["about"]["ask"], ask["env"]["id"]);
    assert_eq!(env["to"], ask["env"]["seat"]);
    let mut turn = topic_turn(
        "report",
        env["seat"].as_str().unwrap(),
        env["id"].as_str().unwrap(),
    );
    for notice in &mut turn[..2] {
        notice["body"]["sender"] = env["sender"].clone();
    }
    turn
}

#[tokio::test]
async fn topic_report_needs_the_original_control_delivery_and_ask() {
    for case in [
        "start",
        "end",
        "end-only",
        "wrong-ask",
        "wrong-sender",
        "wrong-task",
        "wrong-seat",
        "no-delivery",
        "moved",
        "missing-ask",
    ] {
        let mut ask = example("evt.roles.asked.v1", "debug-run");
        let [mut take, mut notice, mut start, mut end] = report_turn(&ask);
        // msg() assigns the ask envelope event-1.
        end["env"]["about"]["ask"] = json!("event-1");
        match case {
            "start" => start["env"]["about"]["ask"] = json!("event-1"),
            "wrong-ask" => end["env"]["about"]["ask"] = json!("other"),
            "wrong-sender" => {
                for event in [&mut take, &mut notice] {
                    event["body"]["sender"] = json!("tester");
                }
            }
            "wrong-task" => ask["env"]["about"]["issue"] = json!(13),
            "wrong-seat" => ask["env"]["seat"] = json!("seat-b"),
            "missing-ask" => {
                end["env"]["about"].as_object_mut().unwrap().remove("ask");
            }
            _ => {}
        }
        let task = if case == "wrong-task" {
            "task.demo.13"
        } else {
            "task.demo.12"
        };
        let mut events = vec![ask];
        if case == "moved" {
            let mut moved = take.clone();
            moved["body"]["seat"]["name"] = json!("seat-b");
            moved["body"]["state"] = json!("ended");
            moved["body"]["end"] = json!("move");
            moved["body"]["moved_to"] = take["body"]["seat"].clone();
            events.push(moved);
        }
        if case != "no-delivery" {
            events.extend([take, notice]);
        }
        if case != "end-only" {
            events.push(start);
        }
        events.push(end);
        let (_, c) = context();
        let p = Projector::default();
        for (i, event) in events.iter().enumerate() {
            apply(&p, &c, event.clone(), i as u64 + 1).await;
        }
        let row = get(&c, task).await;
        if matches!(case, "start" | "end" | "end-only") {
            assert!(row.get("waits").is_none(), "{case}");
        } else {
            assert_eq!(row["state"]["detail"], "report", "{case}");
        }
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
        assert_eq!(
            current_picture(&c).await,
            current_picture(&repaired).await,
            "{case}"
        );
    }
}

#[tokio::test]
async fn control_report_does_not_consume_an_independent_topic_report() {
    let ask = example("evt.roles.asked.v1", "debug-run");
    let mut typed = ask.clone();
    typed["env"].as_object_mut().unwrap().remove("seat");
    typed["env"]["seat_parts"] = topic();
    let [take, notice, start, mut end] = report_turn(&ask);
    end["env"]["about"]["ask"] = json!("event-1");
    let (_, c) = context();
    for (i, event) in [ask, typed, take, notice, start, end]
        .into_iter()
        .enumerate()
    {
        apply(&Projector::default(), &c, event, i as u64 + 1).await;
    }
    assert_eq!(get(&c, "task.demo.12").await["state"]["detail"], "report");
    let [_, _, _, mut second] = topic_turn("report", "seat-d", "report-topic");
    second["body"]["id"] = json!("20261219T093000Z-host-a-topic-demo-12-1-2");
    second["body"]["notes"][0]["seq"] = json!(115924);
    second["env"]["about"]["ask"] = json!("event-2");
    apply(&Projector::default(), &c, second, 7).await;
    assert!(get(&c, "task.demo.12").await.get("waits").is_none());
}
