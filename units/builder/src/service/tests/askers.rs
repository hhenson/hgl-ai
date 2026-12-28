//! hgl-ai#2652: who asked for a build. `bridge-asks.json` has the requests that the
//! bridge's own `Handler::send` put on a scripted hub, with build ids and named steps set here.
use super::*;
use super::{
    faulty::{Fault, Faulty},
    hosts::examples::Examples,
};

/// An implementor, the review of final-x, the final review of x, and a topic.
fn asks() -> Vec<Value> {
    serde_json::from_str(include_str!("../../../tests/fixtures/bridge-asks.json")).unwrap()
}

fn taken(ask: &Value) -> Message {
    let place = hgl_ai_kit::Place::new("REQ", 1);
    Message::decode(ask.to_string().as_bytes(), place).unwrap()
}

fn seat(ask: &Value) -> Seat {
    serde_json::from_value(ask["env"]["seat_parts"].clone()).unwrap()
}

/// The records of all of [`asks`], each as the service saved it from the request.
async fn accepted(h: &Bus, root: &std::path::Path, contracts: &mut Contracts) -> Vec<Doc> {
    // It queues the build and starts none.
    h.doc_create("doc.builder.control.host-a", json!({"state":"draining"}))
        .await
        .unwrap();
    let roots = Examples::new();
    let builder = Builder::new(Contracts::open(&roots.roots()).unwrap(), worker(root).await);
    let ctx = Ctx {
        unit: "builder".into(),
        hub: h.clone(),
    };
    let mut docs = Vec::new();
    for ask in asks() {
        let reply = builder.request(&ctx, &taken(&ask)).await;
        assert_eq!(reply.state, hgl_ai_kit::State::Accepted, "{reply:?}");
        let id = ask["body"]["id"].as_str().unwrap();
        let doc = get(h.as_ref(), id).await.unwrap();
        assert_eq!(doc.value["status"], "queued");
        assert_eq!(doc.value["notify_parts"], ask["env"]["seat_parts"]);
        assert_eq!(doc.value["notify"], Value::Null);
        let errors = contracts.check("doc.builder.build.v2", &doc.value);
        assert!(errors.is_empty(), "{errors:?}");
        docs.push(doc);
    }
    docs
}

async fn end(h: &Bus, doc: &Doc, fields: Value) {
    let mut ended = doc.value.clone();
    let row = ended.as_object_mut().unwrap();
    row.insert("head".into(), "1".repeat(40).into());
    row.insert("recipe_rev".into(), 1.into());
    row.extend(fields.as_object().unwrap().clone());
    h.doc_update(&doc.name, ended, doc.revision).await.unwrap();
}

/// Two of the workers have one written name.
#[tokio::test(start_paused = true)]
async fn after_a_restart_each_result_goes_to_the_exact_seat_that_asked() {
    let roots = Examples::new();
    let mut contracts = Contracts::open(&roots.roots()).unwrap();
    let (memory, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let docs = accepted(&h, root.path(), &mut contracts).await;
    let producer = worker(root.path()).await;
    let asks = asks();
    assert_eq!(seat(&asks[1]).written(), seat(&asks[2]).written());
    for doc in &docs {
        end(&h, doc, json!({"status":"fail"})).await;
    }
    // The builder stops at each boundary of the first one's publication.
    let first = &docs[0].name;
    let note = format!("note.{}", seat(&asks[0]).key().unwrap());
    for (call, point, stored) in [
        ("publish", "evt.builder.built", 0),
        ("note", note.as_str(), 1),
        ("put", first.as_str(), 2),
    ] {
        let away = Faulty::at(&h, call, point, Fault::Away, 1);
        let saved = h.doc_get(first).await.unwrap().unwrap().value;
        assert!(
            publish(away.as_ref(), &saved, &producer.lane)
                .await
                .is_err(),
            "{point}"
        );
        assert_eq!(memory.stored().len(), stored, "{point}");
    }
    for _ in 0..2 {
        let next = worker(root.path()).await;
        next.reconcile_runs(h.clone()).await.unwrap();
    }
    let sent: Vec<_> = memory
        .stored()
        .iter()
        .map(|s| (s.subject.clone(), s.decode().unwrap()))
        .collect();
    assert_eq!(sent.len(), 2 * asks.len(), "{sent:?}");
    for ask in &asks {
        let own: Vec<_> = sent
            .iter()
            .filter(|(_, m)| m.body["id"] == ask["body"]["id"])
            .collect();
        let subject = format!("note.{}", seat(ask).key().unwrap());
        let subjects: Vec<_> = own.iter().map(|(s, _)| s.as_str()).collect();
        assert_eq!(subjects, ["evt.builder.built", subject.as_str()]);
        for ((_, m), contract) in own.iter().zip(["evt.builder.built.v2", "note.build.v1"]) {
            let errors = contracts.check(contract, &m.to_json());
            assert!(errors.is_empty(), "{contract}: {errors:?}");
            assert_eq!(format!("{}.v{}", m.env.kind, m.env.v), contract);
            assert_eq!(m.body["notify_parts"], ask["env"]["seat_parts"]);
            assert_eq!(m.body["notify"], Value::Null);
            let about = m.env.about.as_ref().unwrap();
            assert_eq!(about.ask.as_deref(), ask["env"]["id"].as_str());
            assert_eq!(about.issue, Some(7));
        }
        let note = &own[1].1.env;
        assert_eq!((note.recipient(), &note.to), (Some(seat(ask)), &None));
    }
}

#[tokio::test(start_paused = true)]
async fn a_recovered_ready_failure_sends_the_format_diff_to_its_worker() {
    let roots = Examples::new();
    let mut contracts = Contracts::open(&roots.roots()).unwrap();
    let (memory, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let docs = accepted(&h, root.path(), &mut contracts).await;
    let producer = worker(root.path()).await;
    let id = field(&docs[0].value, "id").unwrap();
    let dir = root.path().join("logs").join(id);
    let checkout = root.path().join("checkout");
    let file = checkout.join("src/some file.rs");
    let header = format!("Diff in {}:10:", file.display());
    let outside = ["/", "home", "/other/private.txt"].concat();
    let second = checkout.join("src/second.rs");
    let log = format!(
        "{header}\n-fn f(){{}}\n+fn f() {{}}\nartifact {outside}\npassword=&quot;SAMPLE_CREDENTIAL&quot;\nDiff in {}:22:\n-old\n+new\n{}",
        second.display(),
        "+formatting output\n".repeat(crate::log::MAX as usize / 12),
    );
    let diagnostic = format!(
        "compiler failure at {}:12\ntoken=SAMPLE_CREDENTIAL\n",
        checkout.join("src/lib.rs").display()
    );
    let compiler_log = format!(
        "{diagnostic}{}finished compiler output\n",
        "trailing compiler output\n".repeat(crate::log::MAX as usize / 12),
    );
    let steps = json!([
        {"name":"fmt","status":"fail","exit":1},
        {"name":"compile","status":"fail","exit":1},
        {"name":"missing","status":"fail","exit":1},
        {"name":"prior","status":"pass","exit":0},
    ]);
    end(
        &h,
        &docs[0],
        json!({
            "status":"fail",
            "test":{"release":true},
            "steps":steps,
            "errors":[{
                "step":"compile", "message":"compiler failure", "count":1, "start":0, "end":diagnostic.len() - 1
            }]
        }),
    )
    .await;
    // Only the producer's saved status names the step log files.
    let saved = get(h.as_ref(), id).await.unwrap().value;
    let mut summary: Summary = serde_json::from_value(saved).unwrap();
    for step in &mut summary.steps {
        step.log = Some(format!("{}.log", step.name));
    }
    crate::store::write_final(&dir, &summary).unwrap();
    std::fs::write(dir.join("fmt.log"), log).unwrap();
    std::fs::write(dir.join("compile.log"), compiler_log).unwrap();
    std::fs::write(dir.join("prior.log"), "output from a passing step").unwrap();
    producer
        .lane
        .remember_log_at(id, &dir, checkout.to_str())
        .unwrap();

    let restarted = worker(root.path()).await;
    restarted.recover(h.as_ref(), id, None).await.unwrap();

    let [event, note] = &memory.stored()[..] else {
        panic!("{:?}", memory.sent_calls());
    };
    let event = event.decode().unwrap();
    let note = note.decode().unwrap();
    assert_eq!(event.env.kind, "evt.builder.built");
    assert_eq!(note.env.kind, "note.build");
    assert_eq!(note.env.recipient(), Some(seat(&asks()[0])));
    let errors = contracts.check("note.build.v1", &note.to_json());
    assert!(errors.is_empty(), "{errors:?}");
    assert!(event.body.get("failure_logs").is_none());
    let record = get(h.as_ref(), id).await.unwrap();
    assert!(record.value.get("failure_logs").is_none());
    let [format, compile] = &note.body["failure_logs"].as_array().unwrap()[..] else {
        panic!("{}", note.body["failure_logs"]);
    };
    assert_eq!(format["step"], "fmt");
    let format = format["text"].as_str().unwrap();
    assert!(
        format.starts_with(concat!(
            "Diff in src/some file.rs:10:\n",
            "-fn f(){}\n+fn f() {}\n",
            "artifact [redacted]\n[redacted]\n",
        )),
        "{format}"
    );
    assert!(format.contains("Diff in src/second.rs:22:\n-old\n+new\n"));
    assert_eq!(compile["step"], "compile");
    let compile = compile["text"].as_str().unwrap();
    assert!(
        compile.starts_with("compiler failure at src/lib.rs:12\n[redacted]\n"),
        "{compile}"
    );
    assert!(compile.ends_with("finished compiler output\n"), "{compile}");
    assert!(format.len() + compile.len() <= 24 << 10);
    assert!(
        !note.body["failure_logs"]
            .to_string()
            .contains("SAMPLE_CREDENTIAL")
    );
}

#[tokio::test(start_paused = true)]
async fn a_failed_build_with_a_test_plan_gives_only_the_event_to_other_seats() {
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    for recipient in [
        json!({"notify":"desk"}),
        json!({"notify_parts":{"kind":"topic","name":"desk","repo":"demo","issue":7}}),
    ] {
        let (memory, h) = hub();
        let mut row = record(FIRST, "fail");
        row["test"] = json!({"release":true});
        row.as_object_mut()
            .unwrap()
            .extend(recipient.as_object().unwrap().clone());
        h.doc_create(&key(FIRST), row.clone()).await.unwrap();
        publish(h.as_ref(), &row, &worker.lane).await.unwrap();
        let [event] = &memory.stored()[..] else {
            panic!("{:?}", memory.sent_calls());
        };
        assert_eq!(event.decode().unwrap().env.kind, "evt.builder.built");
    }
}

/// The tester sends the note of a build that passed, by the event alone.
#[tokio::test(start_paused = true)]
async fn a_worker_s_pass_or_unrun_build_gives_the_event_and_no_note() {
    let roots = Examples::new();
    let mut contracts = Contracts::open(&roots.roots()).unwrap();
    for (fields, contract) in [
        (
            json!({"status":"pass","test":{"release":true}}),
            "evt.builder.built.v2",
        ),
        (
            json!({"status":"not-run","reason":"ended"}),
            "evt.builder.not_run.v1",
        ),
    ] {
        let (memory, h) = hub();
        let root = tempfile::tempdir().unwrap();
        let docs = accepted(&h, root.path(), &mut contracts).await;
        end(&h, &docs[0], fields).await;
        let saved = h.doc_get(&docs[0].name).await.unwrap().unwrap().value;
        let worker = worker(root.path()).await;
        publish(h.as_ref(), &saved, &worker.lane).await.unwrap();
        let [event] = &memory.stored()[..] else {
            panic!("{:?}", memory.sent_calls());
        };
        let event = event.decode().unwrap();
        assert_eq!(format!("{}.v{}", event.env.kind, event.env.v), contract);
        let errors = contracts.check(contract, &event.to_json());
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(event.body["notify_parts"], saved["notify_parts"]);
        // `again` and `fresh` start from what was asked.
        let retry = worker.initial(h.as_ref(), SECOND, saved["asked"].clone());
        assert_eq!(retry["notify_parts"], saved["notify_parts"]);
    }
}

#[test]
fn only_the_bridge_s_stamp_names_the_seat() {
    let ask = &asks()[0];
    let check = |ask: &Value| request::check(&taken(ask)).map_err(|e| e.to_string());
    assert_eq!(check(ask), Ok(()));
    let refused = |change: &dyn Fn(&mut Value), why: &str| {
        let mut ask = ask.clone();
        change(&mut ask);
        assert_eq!(check(&ask), Err(why.into()));
    };
    let written = seat(ask).written();
    refused(
        &|a| a["body"]["notify"] = written.clone().into(),
        "foreign notification seat",
    );
    refused(
        &|a| a["body"]["notify"] = "desk".into(),
        "foreign notification seat",
    );
    refused(
        &|a| a["body"]["notify_parts"] = a["env"]["seat_parts"].clone(),
        "only the bridge names a worker or topic",
    );
    refused(
        &|a| drop(a["env"].as_object_mut().unwrap().remove("seat_parts")),
        "no asking seat",
    );
    for (part, other) in [("repo", json!("other")), ("issue", json!(8))] {
        refused(
            &|a| a["env"]["seat_parts"][part] = other.clone(),
            "the asking seat has another task",
        );
    }
    let topic = asks().pop().unwrap();
    assert_eq!(check(&topic), Ok(()));
    let mut other = topic.clone();
    other["env"]["seat_parts"]["issue"] = 8.into();
    assert_eq!(
        check(&other),
        Err("the asking seat has another task".into())
    );
    refused(
        &|a| a["env"]["sender"] = "operator".into(),
        "role does not match task",
    );
    for purpose in ["gate", "release", "artifact"] {
        refused(
            &|a| a["body"]["purpose"] = purpose.into(),
            "only role builds notify a seat",
        );
    }
    // A control seat's request is as before.
    let control =
        include_str!("../../../../../contracts/builder/req.builder.run.v2.examples/ok/ready.json");
    let mut control: Value = serde_json::from_str(control).unwrap();
    assert_eq!(check(&control), Ok(()));
    control["body"]["notify"] = "another".into();
    assert_eq!(check(&control), Err("foreign notification seat".into()));
}
