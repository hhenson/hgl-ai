//! A task-addressed note can reach a control inbox and run on its topic.
use super::*;

const CONTROL: &str = "seat.control.seat-a";
const TOPIC: &str = "seat.topic.seat-a.demo.12";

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
    for major in [1, 2] {
        for fresh in [false, true] {
            let first = control_build(major);
            let control = seat(&first);
            let mut events = vec![control.clone(), first.clone()];
            let current = if fresh {
                let next = fresh_named(&first);
                events.push(next.clone());
                next
            } else {
                first
            };
            let mut reply = response(&current, control["body"]["seat"].clone());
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
                    "v{major} fresh={fresh} {key}"
                );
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
            assert_eq!(picture(&repaired).await, picture(&c).await);
        }
    }
}

#[tokio::test]
async fn same_named_topic_and_control_do_not_answer_each_other() {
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
        let reply = response(&build, asker);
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

#[tokio::test]
async fn control_requires_the_exact_run_and_delivery_before_topic_admission() {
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
        ] = response(&fresh, control["body"]["seat"].clone());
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
        if case != "no-delivery" {
            events.extend([take, notice]);
        }
        events.extend([start, end]);
        let (_, c) = context();
        for (i, event) in events.into_iter().enumerate() {
            apply(&Projector::default(), &c, event, i as u64 + 1).await;
        }
        assert_eq!(get(&c, CONTROL).await["waits"]["ask"], "pair", "{case}");
        assert_eq!(
            get(&c, "task.demo.12").await["state"]["for"],
            "test",
            "{case}"
        );
    }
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
        assert_eq!(picture(&c).await, picture(&repaired).await, "{case}");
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
