//! A completed run answers the seat and the ask that started it, once.
use super::*;
use hgl_ai_kit::hub::Seat;

const BUILT: &str = "evt.builder.built.v2";
const RUN: &str = "req.tester.run.v1";
const RECORD: &str = "doc.tester.run.v2";

async fn handled_places(service: &mut Running, places: &[Place]) -> Vec<Handled> {
    let last = places.last().expect("expected at least one place");
    let status = service
        .wait(|s| s.handled.iter().any(|(at, _, _)| at == last) || s.stuck.is_some())
        .await;
    assert_eq!(status.stuck, None);
    places
        .iter()
        .map(|place| {
            let mut all = status.handled.iter();
            all.find(|(at, _, _)| at == place).unwrap().2.clone()
        })
        .collect()
}

fn worker_seat(role: &str, repo: &str) -> Value {
    json!({"kind":"worker","role":role,"repo":repo,"issue":7})
}

fn finished(p: &Player) -> Vec<Value> {
    let (first, _) = p.contracts.examples("doc.tester.run.v1").unwrap();
    // The second version keeps copies of the first one's runs: take each run once.
    let copied: Vec<Value> = first.iter().map(|e| e.value["id"].clone()).collect();
    let (mut second, _) = p.contracts.examples(RECORD).unwrap();
    // Only finished examples belong here. Restart recovers a running row
    // without a saved result as another not-run.
    second.retain(|e| {
        !copied.contains(&e.value["id"])
            && matches!(
                e.value["status"].as_str(),
                Some("pass" | "fail" | "stopped")
            )
    });
    assert!(!second.is_empty());
    // The first version has control seats only: a direct ask and two builds.
    let first = first.into_iter().filter(|e| {
        [
            "custom-failed-kept",
            "custom-from-built",
            "ready-from-built",
        ]
        .iter()
        .any(|name| e.file.file_stem().unwrap() == *name)
    });
    first
        .chain(second)
        .map(|e| {
            let mut r = e.value;
            r["host"] = "test-a".into();
            if r["status"] == "stopped" {
                r["status"] = "pass".into();
                r["tests"] = json!({"passed":1,"failed":0,"skipped":0});
            }
            r
        })
        .collect()
}

fn asked(r: &Value) -> (Value, Value) {
    let (event, env) = (&r["asked"]["event"], &r["asked"]["request"]["env"]);
    let ask = if event.is_object() {
        &event["ask"]
    } else {
        &env["id"]
    };
    let seat = match event["notify"].as_str() {
        Some(name) => json!({"kind":"control","name":name}),
        None if event.is_object() => event["notify_parts"].clone(),
        None => match env["seat"].as_str() {
            Some(name) => json!({"kind":"control","name":name}),
            None => env["seat_parts"].clone(),
        },
    };
    (seat, ask.clone())
}

async fn save(h: &dyn Hub, r: &Value) {
    let name = format!("doc.tester.run.{}", r["id"].as_str().unwrap());
    h.doc_create(&name, r.clone()).await.unwrap();
}

/// Exactly one note, and one start where `started`, for the seat of `r`.
fn check_answer(p: &Player, r: &Value, started: bool) {
    let (seat, ask) = asked(r);
    let of_run = |kind: &str, field: &str| -> Vec<Message> {
        events(p, kind)
            .into_iter()
            .filter(|m| m.body[field] == r["id"])
            .collect()
    };
    let notes = of_run("note.test", "id");
    if seat.is_null() {
        assert!(notes.is_empty());
    } else {
        assert_eq!(notes.len(), 1, "{r}");
        let note = &notes[0];
        assert_eq!(json!(note.env.recipient().unwrap()), seat);
        assert_eq!(note.env.id, format!("test-{}", r["id"].as_str().unwrap()));
        assert_eq!(json!(note.env.about.as_ref().unwrap().ask), ask);
        assert_eq!(note.body["build"], r["build"]);
        assert_eq!(note.body["status"], r["status"]);
    }
    if started {
        let starts: Vec<_> = of_run("evt.tester.run", "run")
            .into_iter()
            .filter(|m| m.body["event"] == "started")
            .collect();
        assert_eq!(starts.len(), 1);
        assert_eq!(starts[0].body["asker"], seat);
        assert_eq!(starts[0].body["build"], r["build"]);
        assert_eq!(json!(starts[0].env.about.as_ref().unwrap().ask), ask);
    }
}

#[tokio::test(start_paused = true)]
async fn restart_ends_an_interrupted_fetch_only_once() {
    let e = Examples::new();
    let p = Player::new(&e.roots()).unwrap();
    let h = p.connect("tester");
    let run = fixture(&p, RECORD, "fetching.json");
    save(h.as_ref(), &run).await;
    let dir = tempfile::tempdir().unwrap();
    for _ in 0..2 {
        let w = worker(dir.path());
        w.start(h.clone()).await.unwrap();
        w.shutdown().await;
    }
    let name = format!("doc.tester.run.{}", run["id"].as_str().unwrap());
    let ended = h.doc_get(&name).await.unwrap().unwrap().value;
    assert_eq!(ended["status"], "not-run");
    assert!(ended.get("fetching").is_none());
    assert_eq!(events(&p, "evt.tester.not_run").len(), 1);
}

#[tokio::test(start_paused = true)]
async fn restart_answers_every_kind_of_seat_once_in_both_versions() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let h = p.connect("tester");
    let mut runs = finished(&p);
    let direct_control = |r: &Value| r["asked"]["request"]["env"]["seat"].is_string();
    assert_eq!(runs.iter().filter(|r| direct_control(r)).count(), 1);
    // The first restart has yet to announce these runs. The others lack only a result.
    for (i, r) in runs.iter_mut().enumerate() {
        r["starting"] = true.into();
        r["sent_start"] = (i % 2 == 1).into();
    }
    let mut failed = runs[0].clone();
    failed["id"] = "20261220-120100-cd0010".into();
    failed["status"] = "fail".into();
    runs.push(failed);
    for r in &runs {
        save(h.as_ref(), r).await;
    }
    let mut not_run = runs[0].clone();
    not_run["id"] = "20261220-120200-cd0011".into();
    not_run["status"] = "not-run".into();
    not_run["reason"] = "ended".into();
    not_run["steps"] = json!([]);
    save(h.as_ref(), &not_run).await;
    let dir = tempfile::tempdir().unwrap();
    for _ in 0..2 {
        let w = worker(dir.path());
        w.start(h.clone()).await.unwrap();
        w.shutdown().await;
    }
    for r in &runs {
        check_answer(&p, r, r["sent_start"] == false);
    }
    assert!(
        events(&p, "note.test")
            .iter()
            .all(|m| m.body["id"] != not_run["id"])
    );
    assert_eq!(events(&p, "evt.tester.not_run").len(), 1);
    // Two seats with one rendered name each got their own.
    let mut subjects: Vec<_> = p
        .hub
        .stored()
        .iter()
        .filter(|s| s.subject.starts_with("note."))
        .map(|s| s.subject.clone())
        .collect();
    subjects.sort();
    subjects.dedup();
    for seat in [
        worker_seat("review", "final-x"),
        worker_seat("review-final", "x"),
    ] {
        let seat: Seat = serde_json::from_value(seat).unwrap();
        assert!(subjects.contains(&format!("note.{}", seat.key().unwrap())));
    }
    let errors = p.check_published(&UnitToml::load(&e.manifest()).unwrap());
    assert!(errors.is_empty(), "{errors:?}");
}

#[tokio::test(start_paused = true)]
async fn a_record_with_a_wrong_target_publishes_nothing_on_restart() {
    let e = Examples::new();
    let p = Player::new(&e.roots()).unwrap();
    let h = p.connect("tester");
    let (_, bad) = p.contracts.examples(RECORD).unwrap();
    for (i, file) in crate::asker::WRONG_ASKER.into_iter().enumerate() {
        let e = bad.iter().find(|e| e.file.ends_with(file));
        let e = e.unwrap_or_else(|| panic!("no bad example {file}"));
        let mut r = e.value.clone();
        r["id"] = format!("20261220-130000-cd{i:04}").into();
        r["host"] = "test-a".into();
        r["status"] = "pass".into();
        save(h.as_ref(), &r).await;
    }
    let dir = tempfile::tempdir().unwrap();
    let w = worker(dir.path());
    w.start(h.clone()).await.unwrap();
    w.shutdown().await;
    let sent = |s: &hgl_ai_kit::hub::memory::Stored| {
        s.subject.starts_with("evt.") || s.subject.starts_with("note.")
    };
    let sent: Vec<_> = p.hub.stored().into_iter().filter(sent).collect();
    assert!(sent.is_empty(), "{sent:?}");
}

/// A Ready build in v2, for `seat`, that reuses the packed build of `server`.
pub(super) async fn ready(p: &Player, seat: Value, id: &str, ask: &str, server: &Value) -> Value {
    let mut built = fixture(p, BUILT, "ready-worker.json");
    built["env"]["id"] = format!("built-{ask}").into();
    built["env"]["about"]["ask"] = ask.into();
    built["body"]["id"] = id.into();
    built["body"]["notify_parts"] = seat;
    for k in ["platform", "arch", "steps", "unit"] {
        built["body"][k] = server["body"][k].clone();
    }
    let mut doc = build_doc(p, &built);
    doc["reused"] = json!({"from":server["body"]["id"],"host":"build-a","how":"pass"});
    p.connect("builder")
        .doc_create(&format!("doc.builder.build.{id}"), doc)
        .await
        .unwrap();
    built
}

#[tokio::test]
async fn a_shared_result_answers_each_ask_and_a_replacement_keeps_its_own() {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    let mut p = Player::new(&e.roots()).unwrap();
    p.limit_reads(&manifest);
    let dir = tempfile::tempdir().unwrap();
    let (packed, server) = pack(&p).await;
    let one = worker_seat("impl", "demo");
    let two = json!({"kind":"topic","name":"designer","repo":"demo","issue":7});
    let first = ready(
        &p,
        one.clone(),
        "20261220-020100-ab0010",
        "ask-one",
        &packed,
    )
    .await;
    let second = ready(
        &p,
        two.clone(),
        "20261220-020200-ab0011",
        "ask-two",
        &packed,
    )
    .await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    for built in [&first, &second, &first] {
        deliver(&mut p, &mut service, BUILT, built).await;
        w.drained().await;
    }
    let answers = |p: &Player| -> Vec<(Value, Value, Value)> {
        events(p, "note.test")
            .iter()
            .map(|m| {
                assert_eq!(m.body["status"], "pass");
                (
                    json!(m.env.recipient().unwrap()),
                    json!(m.env.about.as_ref().unwrap().ask),
                    m.body["build"].clone(),
                )
            })
            .collect()
    };
    let of = |built: &Value, seat: &Value| {
        (
            seat.clone(),
            built["env"]["about"]["ask"].clone(),
            built["body"]["id"].clone(),
        )
    };
    assert_eq!(answers(&p), [of(&first, &one), of(&second, &two)]);
    let notes = events(&p, "note.test");
    assert_eq!(notes[1].body["reused"]["from"], notes[0].body["id"]);

    let mut fresh = fixture(&p, "override.tester.v2", "fresh.json");
    fresh["body"]["item"]["id"] = notes[1].body["id"].clone();
    let reply = ask(&mut p, &mut service, "override.tester.v2", &fresh).await;
    assert_eq!(reply.state, State::Done, "{reply:?}");
    w.drained().await;
    assert_eq!(answers(&p)[2..], [of(&second, &two)]);
    let errors = p.check_published(&manifest);
    assert!(errors.is_empty(), "{errors:?}");
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn an_event_must_restate_the_request_of_its_build() {
    let e = Examples::new();
    let p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (packed, server) = pack(&p).await;
    let built = ready(
        &p,
        worker_seat("review", "final-x"),
        "20261220-020100-ab0010",
        "ask-one",
        &packed,
    )
    .await;
    let ctx = Ctx {
        unit: "tester".into(),
        hub: p.connect("tester"),
    };
    let w = worker(dir.path());
    w.start(ctx.hub.clone()).await.unwrap();
    let tester = Tester::new(Contracts::open(&e.roots()).unwrap(), w.clone());
    let mut seat = built.clone();
    seat["body"]["notify_parts"] = worker_seat("review-final", "x");
    let mut ask = built.clone();
    ask["env"]["about"]["ask"] = "ask-two".into();
    let refused = async |event: &Value, why: &str| {
        let handled = tester.handle(&ctx, &message(event)).await;
        assert!(
            matches!(&handled, Handled::Refused(e) if e.starts_with(why)),
            "{why}: {handled:?}"
        );
    };
    refused(&seat, "build answers another ask").await;
    refused(&ask, "build answers another ask").await;
    // The event is sound here, and the builder's record of it is not.
    let builder = p.connect("builder");
    let name = format!(
        "doc.builder.build.{}",
        built["body"]["id"].as_str().unwrap()
    );
    let good = builder.doc_get(&name).await.unwrap().unwrap();
    let mut unasked = good.value.clone();
    unasked.as_object_mut().unwrap().remove("asked");
    let first = builder.doc_update(&name, unasked, good.revision).await;
    let mut at = first.unwrap();
    refused(&built, "invalid build document").await;
    // The build and its event agree on what nobody asked for.
    let commit = "c".repeat(40);
    for (k, v, why) in [
        ("unit", json!("another"), "build was asked for another unit"),
        ("issue", json!(8), "build is for another task"),
        ("repo", json!("other"), "build is for another task"),
        ("head", json!(commit), "build is of another commit"),
    ] {
        let mut other = good.value.clone();
        assert_ne!(other["asked"]["request"]["body"][k], v);
        other["asked"]["request"]["body"][k] = v;
        at = builder.doc_update(&name, other, at).await.unwrap();
        refused(&built, why).await;
    }
    let (mut other, mut moved) = (good.value.clone(), built.clone());
    other["head"] = commit.clone().into();
    moved["body"]["head"] = commit.clone().into();
    moved["env"]["about"]["head"] = commit.into();
    at = builder.doc_update(&name, other, at).await.unwrap();
    refused(&moved, "build is of another commit").await;
    builder.doc_delete(&name, at).await.unwrap();
    refused(&built, "unknown build").await;
    builder.doc_create(&name, good.value).await.unwrap();
    // v1 has no parts. A failed v2 event is not read as v1. v3 takes this body too, so the
    // version that the tester does not know is one that no contract has.
    let (_, bad) = p.contracts.examples(BUILT).unwrap();
    let mut wrong: Vec<_> = bad.into_iter().map(|e| e.value).collect();
    let mut old = built.clone();
    old["env"]["v"] = 1.into();
    let mut new = built.clone();
    new["env"]["v"] = 99.into();
    wrong.extend([old, new]);
    for wrong in &wrong {
        let handled = tester.handle(&ctx, &message(wrong)).await;
        assert!(matches!(handled, Handled::Refused(_)), "{handled:?}");
    }
    let runs = ctx.hub.doc_keys("doc.tester.run.").await.unwrap();
    assert!(runs.is_empty(), "{runs:?}");
    for kind in ["evt.tester.run", "evt.tester.not_run", "note.test"] {
        assert!(events(&p, kind).is_empty(), "{kind}");
    }
    assert_eq!(tester.handle(&ctx, &message(&built)).await, Handled::Done);
    w.drained().await;
    assert_eq!(events(&p, "note.test").len(), 1);
    w.shutdown().await;
    server.abort();
}

/// The builder's events for named tests, and a last one that is good.
#[tokio::test]
async fn an_event_with_other_or_unusable_tests_starts_no_run() {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (packed, server) = pack(&p).await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    let mut good = fixture(&p, BUILT, "iterate-topic.json");
    assert_eq!(good["body"]["test"], json!({"steps":["unit"],"times":2}));
    for k in ["platform", "arch", "steps", "unit"] {
        good["body"][k] = packed["body"][k].clone();
    }
    // What the build was asked, and what its event says.
    let two = json!({"steps":["unit"],"times":2});
    let cases = [
        (two.clone(), json!({"steps":["unit"],"times":1})),
        (two.clone(), json!({"steps":["unit"]})),
        (two.clone(), json!({"steps":["night"],"times":2})),
        (
            json!({"steps":["unit"],"times":2.0}),
            json!({"steps":["unit"],"times":1}),
        ),
        (json!({"steps":["unit","unit"]}), Value::Null),
        (json!({"steps":[]}), Value::Null),
        (two.clone(), Value::Null),
        // Each of these counts is two.
        (json!({"steps":["unit"],"times":2.0}), Value::Null),
        (json!({"steps":["unit"],"times":2.0}), two),
    ];
    let mut places = Vec::new();
    for (i, (asked, said)) in cases.iter().enumerate() {
        let mut built = good.clone();
        built["env"]["id"] = format!("built-tests-{i}").into();
        built["body"]["id"] = format!("20261220-060100-ab001{i}").into();
        built["body"]["test"] = asked.clone();
        let id = built["body"]["id"].as_str().unwrap();
        p.connect("builder")
            .doc_create(&format!("doc.builder.build.{id}"), build_doc(&p, &built))
            .await
            .unwrap();
        if !said.is_null() {
            built["body"]["test"] = said.clone();
        }
        places.push(p.give_raw(BUILT, &built).unwrap());
    }
    let handled = handled_places(&mut service, &places).await;
    let refused = |why: &str| Handled::Refused(why.into());
    let other = refused("build was asked for other tests");
    let unusable = refused("invalid named tests");
    assert_eq!(
        handled,
        [
            other.clone(),
            other.clone(),
            other.clone(),
            other,
            unusable.clone(),
            unusable,
            Handled::Done,
            Handled::Done,
            Handled::Done
        ]
    );
    w.drained().await;
    let h = p.connect("tester");
    assert_eq!(h.doc_keys("doc.tester.run.").await.unwrap().len(), 3);
    assert!(events(&p, "evt.tester.not_run").is_empty());
    let notes = events(&p, "note.test");
    assert_eq!(notes.len(), 3);
    for note in notes {
        assert_eq!(note.body["status"], "pass");
        assert_eq!(note.body["tests"]["passed"], 2);
    }
    let mut starts = events(&p, "evt.tester.run");
    starts.retain(|m| m.body["event"] == "started");
    assert_eq!(starts.len(), 3);
    assert!(starts.iter().all(|m| m.body["times"] == json!(2)));
    let errors = p.check_published(&manifest);
    assert!(errors.is_empty(), "{errors:?}");
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
}

/// The seat and the ask are right in each, so only the task tells them apart.
#[tokio::test]
async fn an_event_for_another_task_starts_no_run() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (packed, server) = pack(&p).await;
    let seat = worker_seat("impl", "demo");
    let good = ready(&p, seat, "20261220-020100-ab0010", "ask-one", &packed).await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    let mut places = Vec::new();
    for (k, v) in [
        ("issue", json!(8)),
        ("issue", Value::Null),
        ("repo", json!("other")),
    ] {
        let mut wrong = good.clone();
        assert_ne!(wrong["env"]["about"][k], v);
        wrong["env"]["id"] = format!("built-other-{}", places.len()).into();
        let about = wrong["env"]["about"].as_object_mut().unwrap();
        about.remove(k);
        if !v.is_null() {
            about.insert(k.into(), v);
        }
        places.push(p.give_raw(BUILT, &wrong).unwrap());
    }
    let mut wrong = good.clone();
    wrong["env"]["id"] = "built-other-body".into();
    wrong["body"]["repo"] = "other".into();
    places.push(p.give_raw(BUILT, &wrong).unwrap());
    places.push(p.give_raw(BUILT, &good).unwrap());
    let handled = handled_places(&mut service, &places).await;
    let other = Handled::Refused("build is for another task".into());
    assert_eq!(
        handled,
        [
            other.clone(),
            other.clone(),
            other.clone(),
            other,
            Handled::Done
        ]
    );
    w.drained().await;
    let h = p.connect("tester");
    assert_eq!(h.doc_keys("doc.tester.run.").await.unwrap().len(), 1);
    let starts = events(&p, "evt.tester.run");
    assert_eq!(starts[0].body["task"], json!({"repo":"demo","issue":7}));
    assert_eq!(events(&p, "note.test").len(), 1);
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
}

/// Refused before there is a run, so the event's own id is free for a right one.
#[tokio::test]
async fn an_event_that_restates_its_build_wrongly_leaves_its_run_id_free() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (packed, server) = pack(&p).await;
    let seat = worker_seat("impl", "demo");
    let mut good = ready(&p, seat, "20261220-020100-ab0010", "ask-one", &packed).await;
    let h = p.connect("builder");
    let name = "doc.builder.build.20261220-020100-ab0010";
    let mut doc = h.doc_get(name).await.unwrap().unwrap();
    for v in [&mut good["body"], &mut doc.value] {
        v["tree"] = "d".repeat(40).into();
    }
    h.doc_update(name, doc.value, doc.revision).await.unwrap();
    let (w, mut service) = start(&p, &e, dir.path()).await;
    let mut places = Vec::new();
    for (at, v) in [
        ("/body/tree", json!("c".repeat(40))),
        ("/body/test_plan", json!([{"name":"unit"}])),
        ("/env/about/head", json!("c".repeat(40))),
    ] {
        let mut wrong = good.clone();
        let (parent, key) = at.rsplit_once('/').unwrap();
        wrong.pointer_mut(parent).unwrap()[key] = v;
        places.push(p.give_raw(BUILT, &wrong).unwrap());
    }
    places.push(p.give_raw(BUILT, &good).unwrap());
    let handled = handled_places(&mut service, &places).await;
    let refused = |why: &str| Handled::Refused(why.into());
    assert_eq!(
        handled,
        [
            refused("build is of another tree"),
            refused("build leaves out other steps than its event says"),
            refused("build is for another commit of its task"),
            Handled::Done
        ]
    );
    w.drained().await;
    assert!(events(&p, "evt.tester.not_run").is_empty());
    let notes = events(&p, "note.test");
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].body["status"], "pass");
    assert_eq!(notes[0].body["tree"], good["body"]["tree"]);
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
}

/// The first event is valid by its contract, and no try would ever take it.
#[tokio::test]
async fn an_event_with_a_seat_that_cannot_ask_holds_up_no_later_one() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (built, server) = pack(&p).await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    let mut wrong = built.clone();
    assert_eq!(wrong["body"]["purpose"], "gate");
    wrong["env"]["id"] = "evt-with-a-seat".into();
    wrong["body"]["notify"] = "seat-a".into();
    let first = p.give_raw("evt.builder.built.v1", &wrong).unwrap();
    let next = p.give_raw("evt.builder.built.v1", &built).unwrap();
    assert_eq!(
        handled_places(&mut service, &[first, next]).await,
        [
            Handled::Refused("no seat asks for this run".into()),
            Handled::Done,
        ]
    );
    w.drained().await;
    assert_eq!(events(&p, "evt.tester.verdict").len(), 1);
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn a_rehearsal_that_states_its_scope_is_accepted_and_ends_as_retired() {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let h = p.connect("tester");
    rehearsals::store(&p, &fixture(&p, RUN, "rehearsal.json")).await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    for (i, (k, v)) in [
        ("times", json!(2)),
        ("repo", json!("demo")),
        ("build", json!("20261218-150101-0a0b0c")),
    ]
    .into_iter()
    .enumerate()
    {
        let mut request = fixture(&p, RUN, "rehearsal.json");
        let id = format!("20261218-180001-00000{i}");
        request["env"]["id"] = format!("rehearsal-{i}").into();
        request["body"]["id"] = id.clone().into();
        request["body"][k] = v.clone();
        let first = ask(&mut p, &mut service, RUN, &request).await;
        assert_eq!(first.state, State::Accepted, "{k}: {first:?}");
        w.drained().await;
        let ended = events(&p, "evt.tester.not_run");
        assert_eq!(ended.len(), i + 1);
        assert_eq!(ended[i].body["reason"], "rehearsals retired");
        assert_eq!(ended[i].body[k], v);
        // Renewed, also when an older tester wrote the run without it.
        for older in [false, true] {
            if older {
                let name = format!("doc.tester.run.{id}");
                let mut run = h.doc_get(&name).await.unwrap().unwrap();
                match k {
                    "repo" => run.value[k] = "deploy".into(),
                    _ => drop(run.value.as_object_mut().unwrap().remove(k)),
                }
                h.doc_update(&name, run.value, run.revision).await.unwrap();
            }
            request["env"]["id"] = format!("rehearsal-{i}-{older}").into();
            let again = ask(&mut p, &mut service, RUN, &request).await;
            assert_eq!(again, first.clone().repeated(), "{k} {older}");
        }
    }
    let errors = p.check_published(&manifest);
    assert!(errors.is_empty(), "{errors:?}");
    service.stop().await.unwrap();
    w.shutdown().await;
}

#[tokio::test]
async fn direct_asks_of_a_worker_and_a_topic_are_answered_by_parts() {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    let mut p = Player::new(&e.roots()).unwrap();
    p.limit_reads(&manifest);
    let dir = tempfile::tempdir().unwrap();
    let (built, server) = pack(&p).await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    let mut asks = Vec::new();
    for (i, seat) in [
        worker_seat("review", "final-x"),
        worker_seat("review-final", "x"),
        json!({"kind":"topic","name":"designer","repo":"demo","issue":7}),
    ]
    .into_iter()
    .enumerate()
    {
        let mut req = requests::custom(&p, &built);
        req["env"]["id"] = format!("ask-{i}").into();
        req["body"]["id"] = format!("20261220-110100-cd010{i}").into();
        req["env"].as_object_mut().unwrap().remove("seat");
        req["body"].as_object_mut().unwrap().remove("notify");
        req["env"]["seat_parts"] = seat;
        // A rendered name in the body is refused whatever it says.
        let mut named = req.clone();
        named["env"]["id"] = format!("named-{i}").into();
        named["body"]["notify"] = "final-x-7-review".into();
        assert_eq!(
            ask(&mut p, &mut service, RUN, &named).await.state,
            State::Refused
        );
        let reply = ask(&mut p, &mut service, RUN, &req).await;
        assert_eq!(reply.state, State::Accepted, "{reply:?}");
        w.drained().await;
        asks.push(req);
    }
    // The run of one seat is not another's, though their names are one.
    let mut other = asks[0].clone();
    other["env"]["id"] = "ask-other".into();
    other["env"]["seat_parts"] = asks[1]["env"]["seat_parts"].clone();
    let refused = ask(&mut p, &mut service, RUN, &other).await;
    assert_eq!(refused.state, State::Refused, "{refused:?}");
    service.stop().await.unwrap();
    w.shutdown().await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    let again = ask(&mut p, &mut service, RUN, &asks[0]).await;
    assert!(again.repeated, "{again:?}");
    w.drained().await;
    let notes = events(&p, "note.test");
    assert_eq!(notes.len(), asks.len());
    for (note, req) in notes.iter().zip(&asks) {
        assert_eq!(
            json!(note.env.recipient().unwrap()),
            req["env"]["seat_parts"]
        );
        assert_eq!(
            json!(note.env.about.as_ref().unwrap().ask),
            req["env"]["id"]
        );
        assert_eq!(note.body["id"], req["body"]["id"]);
        assert_eq!(note.body["build"], built["body"]["id"]);
    }
    let errors = p.check_published(&manifest);
    assert!(errors.is_empty(), "{errors:?}");
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn a_retry_answers_the_first_ask_of_a_worker() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let h = p.connect("tester");
    let (packed, server) = pack(&p).await;
    let seat = worker_seat("impl", "demo");
    let built = ready(
        &p,
        seat.clone(),
        "20261220-020100-ab0010",
        "ask-one",
        &packed,
    )
    .await;
    let mut old = finished(&p)
        .into_iter()
        .find(|r| r["purpose"] == "ready" && r["notify_parts"] == seat)
        .unwrap();
    old["build"] = built["body"]["id"].clone();
    old["asked"]["event"]["build"] = built["body"]["id"].clone();
    old["asked"]["event"]["ask"] = "ask-one".into();
    old["asked"]["event"]["unit"] = packed["body"]["unit"].clone();
    old["status"] = "not-run".into();
    old["reason"] = "ended".into();
    old["published"] = true.into();
    for k in ["platform", "arch", "unit"] {
        old[k] = packed["body"][k].clone();
    }
    save(h.as_ref(), &old).await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    let mut again = fixture(&p, "req.tester.again.v1", "deploy.json");
    again["body"]["id"] = old["id"].clone();
    let reply = ask(&mut p, &mut service, "req.tester.again.v1", &again).await;
    assert_eq!(reply.state, State::Accepted, "{reply:?}");
    w.drained().await;
    let notes = events(&p, "note.test");
    assert_eq!(notes.len(), 1, "{:?}", events(&p, "evt.tester.not_run"));
    assert_eq!(json!(notes[0].env.recipient().unwrap()), seat);
    assert_eq!(
        notes[0].env.about.as_ref().unwrap().ask.as_deref(),
        Some("ask-one")
    );
    assert_ne!(notes[0].body["id"], old["id"]);
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn a_result_with_a_wrong_target_is_not_reused() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let h = p.connect("tester");
    let (built, server) = pack(&p).await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    let deliver_as = |id: &str| {
        let mut next = built.clone();
        next["env"]["id"] = id.into();
        next
    };
    deliver_build(&mut p, &mut service, &deliver_as("gate-1")).await;
    w.drained().await;
    let first = events(&p, "evt.tester.verdict")[0].body["id"].clone();
    let name = format!("doc.tester.run.{}", first.as_str().unwrap());
    let mut doc = h.doc_get(&name).await.unwrap().unwrap();
    doc.value["notify_parts"] = worker_seat("impl", "demo");
    h.doc_update(&name, doc.value, doc.revision).await.unwrap();
    for id in ["gate-2", "gate-3"] {
        deliver_build(&mut p, &mut service, &deliver_as(id)).await;
        w.drained().await;
    }
    let verdicts = events(&p, "evt.tester.verdict");
    assert_eq!(verdicts.len(), 3);
    assert!(verdicts[1].body.get("reused").is_none());
    assert_eq!(verdicts[2].body["reused"]["from"], verdicts[1].body["id"]);
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
}

/// A renewal is answered from the saved row, so the row must still name its asker.
#[tokio::test]
async fn a_row_that_lost_its_asker_answers_no_renewal() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let h = p.connect("tester");
    let (built, server) = pack(&p).await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    let mut req = requests::custom(&p, &built);
    req["env"].as_object_mut().unwrap().remove("seat");
    req["body"].as_object_mut().unwrap().remove("notify");
    req["env"]["seat_parts"] = worker_seat("impl", "demo");
    let reply = ask(&mut p, &mut service, RUN, &req).await;
    assert_eq!(reply.state, State::Accepted, "{reply:?}");
    w.drained().await;
    let mut renew = |id: &str| {
        req["env"]["id"] = id.into();
        req.clone()
    };
    let good = ask(&mut p, &mut service, RUN, &renew("again-1")).await;
    assert!(good.repeated, "{good:?}");
    let name = format!("doc.tester.run.{}", req_id(&renew("again-1")));
    let mut doc = h.doc_get(&name).await.unwrap().unwrap();
    doc.value["notify_parts"] = worker_seat("review", "demo");
    h.doc_update(&name, doc.value, doc.revision).await.unwrap();
    let wrong = ask(&mut p, &mut service, RUN, &renew("again-2")).await;
    assert_eq!(wrong.state, State::Refused);
    assert_eq!(
        wrong.reason.as_deref(),
        Some("destination is not the asking seat")
    );
    assert_eq!(events(&p, "note.test").len(), 1);
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
}

fn req_id(req: &Value) -> &str {
    req["body"]["id"].as_str().unwrap()
}

/// The builder's record cannot be read for now. Requests go on, and the event
/// is tried again.
#[tokio::test]
async fn an_unreachable_build_record_holds_up_no_request() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (packed, server) = pack(&p).await;
    let id = "20261220-020100-ab0010";
    let built = ready(&p, worker_seat("impl", "demo"), id, "ask-one", &packed).await;
    let hub = cut::Cut::new(p.connect("tester"));
    let (w, mut service) = start_on(hub.clone(), &e, dir.path()).await;
    let record = format!("doc.builder.build.{id}");
    hub.fail_next_read(&record);
    let place = p.give_raw(BUILT, &built).unwrap();
    service.wait(|s| s.stuck.is_some()).await;
    let log = fixture(&p, "req.tester.log.v1", "step.json");
    let reply = ask(&mut p, &mut service, "req.tester.log.v1", &log).await;
    assert_eq!(reply, Reply::refused("unknown run"));
    assert!(events(&p, "evt.tester.run").is_empty());
    p.clock.advance(chrono::Duration::minutes(1));
    let status = service
        .wait(|s| s.handled.iter().any(|(at, _, _)| at == &place))
        .await;
    assert_eq!(status.handled.last().unwrap().2, Handled::Done);
    w.drained().await;
    let notes = events(&p, "note.test");
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].body["status"], "pass");
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
}

/// Each fits the hub's message limit, and leaves no room for a result.
#[tokio::test]
async fn an_event_too_large_for_a_run_is_refused_and_the_next_one_runs() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (built, server) = pack(&p).await;
    let mut night = build_doc(&p, &built);
    night["id"] = "20261219-110000-abcdef".into();
    night["purpose"] = "artifact".into();
    night["base_sha"] = night["head"].clone();
    p.connect("builder")
        .doc_create("doc.builder.build.20261219-110000-abcdef", night)
        .await
        .unwrap();
    let (w, mut service) = start(&p, &e, dir.path()).await;
    let mut tick = fixture(&p, "evt.scheduler.tick.v1", "slot.json");
    tick["body"]["schedule"] = "nightly".into();
    let mut places = Vec::new();
    for (contract, event) in [
        ("evt.builder.built.v1", &built),
        ("evt.scheduler.tick.v1", &tick),
    ] {
        let mut large = event.clone();
        large["env"]["id"] = format!("large-{}", places.len()).into();
        large["env"]["about"]["extra"] = "x".repeat(900 << 10).into();
        assert!(
            serde_json::to_vec(&large).unwrap().len() < hgl_ai_kit::hub::nats::MAX_MESSAGE_BYTES
        );
        places.push(p.give_raw(contract, &large).unwrap());
    }
    places.push(p.give_raw("evt.builder.built.v1", &built).unwrap());
    let handled = handled_places(&mut service, &places).await;
    let large = Handled::Refused("test request leaves no space for results".into());
    assert_eq!(handled, [large.clone(), large, Handled::Done]);
    w.drained().await;
    assert_eq!(events(&p, "evt.tester.verdict").len(), 1);
    let h = p.connect("tester");
    assert_eq!(h.doc_keys("doc.tester.run.").await.unwrap().len(), 1);
    assert!(h.doc_keys("doc.tester.nightly.").await.unwrap().is_empty());
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
}

/// hgl-ai#4213: the run ended as not run, and no note reached the worker.
#[tokio::test]
async fn a_worker_whose_step_names_a_missing_file_is_told_at_the_first_try() {
    told_at_the_first_try(
        "toolchain/test-live",
        "test command could not start: toolchain/test-live of `run` is missing",
    )
    .await;
}

/// hgl-ai#7140: the run was asked for again three times, and went to the operator.
#[tokio::test]
async fn a_worker_whose_step_has_a_command_that_cannot_start_is_told_at_the_first_try() {
    told_at_the_first_try(
        "tar -xf artifacts/x/x.tar.gz one two && tests/check",
        "test command cannot start: `tar -xf artifacts/x/x.tar.gz one two` is not accepted; \
         accepted, joined by `&&`: `cd DIR`, `tar -xf artifacts/PATH`, \
         a program with a slash in its name; the last is a program; paths are relative, no `..`",
    )
    .await;
}

/// hgl-ai#7140: the note keeps the paths of a test, so the reason has none of the command.
#[tokio::test]
async fn a_worker_is_told_the_number_of_a_part_with_an_absolute_path() {
    told_at_the_first_try(
        r#"tests/check && sh -c "case x in x)//srv/private;; esac""#,
        "test command cannot start: part 2 of `run` is not accepted; \
         accepted, joined by `&&`: `cd DIR`, `tar -xf artifacts/PATH`, \
         a program with a slash in its name; the last is a program; paths are relative, no `..`",
    )
    .await;
}

/// A step with the command `run` fails for `why`, and its worker has the note.
async fn told_at_the_first_try(run: &str, why: &str) {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    let mut p = Player::new(&e.roots()).unwrap();
    p.limit_reads(&manifest);
    let dir = tempfile::tempdir().unwrap();
    let recipe = format!(
        "repo='demo'
unit='builder'
[[step]]
name='live'
run='{run}'
parser='cargo'
"
    );
    let own = BTreeMap::from([("artifacts/pack/tests.toml".into(), recipe.into_bytes())]);
    let (packed, server) = pack_with(&p, own).await;
    let seat = worker_seat("impl", "demo");
    let built = ready(
        &p,
        seat.clone(),
        "20261220-020100-ab0010",
        "ask-one",
        &packed,
    )
    .await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    deliver(&mut p, &mut service, BUILT, &built).await;
    w.drained().await;
    assert!(events(&p, "evt.tester.not_run").is_empty());
    let notes = events(&p, "note.test");
    assert_eq!(notes.len(), 1);
    let (env, body) = (&notes[0].env, &notes[0].body);
    assert_eq!(json!(env.recipient().unwrap()), seat);
    assert_eq!(json!(env.about.as_ref().unwrap().ask), "ask-one");
    assert_eq!(body["status"], "fail");
    assert_eq!(body["steps"][0]["reason"], why);
    let told = body["tests"]["failures"][0]["message"].as_str().unwrap();
    assert!(told.starts_with(why), "{told}");
    let errors = p.check_published(&manifest);
    assert!(errors.is_empty(), "{errors:?}");
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
}

/// hgl-ai#3189: `asked` stays with the record, so the result itself must name the seat.
#[tokio::test(start_paused = true)]
async fn a_result_after_a_restart_names_the_seat_that_its_record_has_in_asked_alone() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let h = p.connect("tester");
    let mut runs = Vec::new();
    for (n, file) in ["ready-worker.json", "ready-control.json"]
        .iter()
        .enumerate()
    {
        for (m, status) in ["pass", "not-run"].iter().enumerate() {
            let mut r = fixture(&p, RECORD, file);
            r["id"] = format!("20261220-14000{n}-cd000{m}").into();
            r["host"] = "test-a".into();
            r["status"] = (*status).into();
            if *status == "not-run" {
                r["reason"] = "ended".into();
                r["not_run_cause"] = "ended".into();
                r["steps"] = json!([]);
            }
            for k in ["notify", "notify_parts"] {
                r.as_object_mut().unwrap().remove(k);
            }
            save(h.as_ref(), &r).await;
            runs.push(r);
        }
    }
    let dir = tempfile::tempdir().unwrap();
    for _ in 0..2 {
        let w = worker(dir.path());
        w.start(h.clone()).await.unwrap();
        w.shutdown().await;
    }
    for r in &runs {
        let kind = match r["status"] == "pass" {
            true => "evt.tester.verdict",
            false => "evt.tester.not_run",
        };
        let sent = events(&p, kind);
        let sent: Vec<_> = sent.iter().filter(|m| m.body["id"] == r["id"]).collect();
        assert_eq!(sent.len(), 1, "{r}");
        let event = &r["asked"]["event"];
        for k in ["notify", "notify_parts"] {
            assert_eq!(sent[0].body.get(k), event.get(k), "{r}");
        }
        assert_eq!(json!(sent[0].env.about.as_ref().unwrap().ask), event["ask"]);
    }
    let errors = p.check_published(&UnitToml::load(&e.manifest()).unwrap());
    assert!(errors.is_empty(), "{errors:?}");
}

/// Ask again for the stopped run `old` and wait for the end of the retry. Its record.
async fn retried(p: &mut Player, service: &mut Running, w: &Worker, old: &Value) -> Value {
    let mut again = fixture(p, "req.tester.again.v1", "deploy.json");
    again["body"]["id"] = old["id"].clone();
    let reply = ask(p, service, "req.tester.again.v1", &again).await;
    assert_eq!(reply.state, State::Accepted, "{reply:?}");
    w.drained().await;
    let id = reply.value.unwrap()["id"].as_str().unwrap().to_owned();
    let name = format!("doc.tester.run.{id}");
    let h = p.connect("tester");
    h.doc_get(&name).await.unwrap().unwrap().value
}

/// hgl-ai#3189: the record has its task in the request that it keeps, and nowhere else.
#[tokio::test]
async fn a_retry_of_a_direct_ask_is_of_the_task_in_its_request_until_that_closes() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let h = p.connect("tester");
    let (built, server) = pack(&p).await;
    let mut old = fixture(&p, RECORD, "direct-topic.json");
    assert!(old["about"].is_null());
    old["published"] = true.into();
    let b = &built["body"];
    for k in ["repo", "platform", "arch", "unit", "head", "base_sha"] {
        old[k] = b[k].clone();
    }
    old["builder"] = b["host"].clone();
    old["build"] = b["id"].clone();
    old["asked"]["request"]["body"]["build"] = b["id"].clone();
    save(h.as_ref(), &old).await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    let name = format!("doc.tester.run.{}", old["id"].as_str().unwrap());
    let saved = h.doc_get(&name).await.unwrap().unwrap();
    let mut wrong = old.clone();
    wrong["about"] = old["asked"]["request"]["env"]["about"].clone();
    wrong["about"]["issue"] = 8.into();
    let revision = h.doc_update(&name, wrong, saved.revision).await.unwrap();
    let mut again = fixture(&p, "req.tester.again.v1", "deploy.json");
    again["body"]["id"] = old["id"].clone();
    again["env"]["id"] = "again-with-wrong-task".into();
    let reply = ask(&mut p, &mut service, "req.tester.again.v1", &again).await;
    assert_eq!(reply.state, State::Refused, "{reply:?}");
    assert_eq!(reply.reason.as_deref(), Some("run is for another task"));
    assert_eq!(
        h.doc_keys("doc.tester.run.").await.unwrap(),
        std::slice::from_ref(&name)
    );
    h.doc_update(&name, old.clone(), revision).await.unwrap();
    let row = retried(&mut p, &mut service, &w, &old).await;
    assert_eq!(row["status"], "pass", "{row}");
    let task = json!({"repo":"demo","issue":7});
    for kind in ["evt.tester.run", "evt.tester.progress"] {
        let sent = events(&p, kind);
        assert!(!sent.is_empty(), "{kind}");
        for m in sent {
            assert_eq!(m.body["task"], task, "{kind}");
            assert_eq!(m.env.about.unwrap().issue, Some(7), "{kind}");
        }
    }
    let mut closed = fixture(&p, "evt.coordinator.decision.v2", "assign.json");
    closed["env"]["about"] = task;
    closed["body"]["action"] = "closed".into();
    deliver(&mut p, &mut service, "evt.coordinator.decision.v2", &closed).await;
    let name = format!("doc.tester.run.{}", row["id"].as_str().unwrap());
    let row = h.doc_get(&name).await.unwrap().unwrap().value;
    assert_eq!(row["gone"], true, "{row}");
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
}

/// hgl-ai#3189: the tests are of one build and run on the artifacts of another, which
/// the record names in its event alone.
#[tokio::test]
async fn a_retry_of_a_custom_run_has_the_build_under_test_beside_its_own() {
    const CHECK: &str = "artifacts/pack/tests/check";
    let carrier = "20261220-050100-ab0011";
    // Passes only by the program of the build under test.
    let program = r#"#!/bin/sh
set -eu
other="$HGL_AI_UNDER_TEST/pack/tests/check"
if grep -q UNDER_TEST "$other"; then exit 1; fi
exec "$other"
"#;
    for (record, file) in [
        ("doc.tester.run.v1", "custom-from-built.json"),
        (RECORD, "custom-final-review-x.json"),
    ] {
        let e = Examples::new();
        let mut p = Player::new(&e.roots()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let h = p.connect("tester");
        let own = BTreeMap::from([(format!("{carrier}:{CHECK}"), program.into())]);
        let (tested, server) = pack_with(&p, own).await;
        let mut old = fixture(&p, record, file);
        assert!(old["for"].is_null());
        let mut built = fixture(&p, BUILT, "custom-final-review-x.json");
        built["env"]["about"]["repo"] = tested["body"]["repo"].clone();
        built["env"]["about"]["ask"] = old["asked"]["event"]["ask"].clone();
        let b = &mut built["body"];
        b["id"] = carrier.into();
        b["for"] = tested["body"]["id"].clone();
        b["test"] = json!({"steps":["unit"],"times":old["times"]});
        for k in ["repo", "platform", "arch", "steps", "unit"] {
            b[k] = tested["body"][k].clone();
        }
        b.as_object_mut().unwrap().remove("notify_parts");
        for k in ["notify", "notify_parts"] {
            if let Some(seat) = old["asked"]["event"].get(k) {
                b[k] = seat.clone();
            }
        }
        p.connect("builder")
            .doc_create(
                &format!("doc.builder.build.{carrier}"),
                build_doc(&p, &built),
            )
            .await
            .unwrap();
        let b = &built["body"];
        for k in ["repo", "platform", "arch", "unit", "head"] {
            old[k] = b[k].clone();
        }
        old["builder"] = b["host"].clone();
        old["build"] = carrier.into();
        old["host"] = "test-a".into();
        old["status"] = "not-run".into();
        old["reason"] = "ended".into();
        old["published"] = true.into();
        let event = &mut old["asked"]["event"];
        event["build"] = carrier.into();
        event["steps"] = json!(["unit"]);
        for k in ["unit", "for"] {
            event[k] = b[k].clone();
        }
        save(h.as_ref(), &old).await;
        let (w, mut service) = start(&p, &e, dir.path()).await;
        let row = retried(&mut p, &mut service, &w, &old).await;
        assert_eq!(row["status"], "pass", "{file}: {row}");
        assert_eq!(row["build"], carrier, "{file}");
        assert_eq!(row["for"], tested["body"]["id"], "{file}");
        assert_eq!(row["tests"]["passed"], old["times"], "{file}");
        service.stop().await.unwrap();
        w.shutdown().await;
        server.abort();
    }
}
