use hgl_ai_kit::{Message, Place, clock::parse_stamp};
use hgl_ai_lander::queue::{Queue, Settlement, Withdrawal, read_document};
use serde_json::{Value, json};

/// The default of `figures.overdue_seconds`.
const OVERDUE: u32 = 30 * 60;

#[test]
fn release_suites_use_packed_cargo_targets_and_stable_libtest() {
    let recipe: Value = toml::from_str(include_str!("../tests.toml")).unwrap();
    let steps = recipe["step"].as_array().unwrap();
    let nightly: &[&str] = &["main", "nightly", "release", "workflow-dispatch"];
    let expected = [
        ("unit", "tests/hgl_ai_lander", &[][..], Some(nightly)),
        ("cli", "tests/hgl-ai-lander", &[][..], Some(nightly)),
        ("contracts", "tests/contracts", &["step:unit"], None),
    ];
    assert_eq!(steps.len(), expected.len());
    for (step, (name, run, needs, on)) in steps.iter().zip(expected) {
        assert_eq!(step["name"], name);
        assert_eq!(step["run"], run, "{name}");
        assert_eq!(step["needs"].as_array().cloned().unwrap_or_default(), needs);
        assert_eq!(
            step.get("on").and_then(Value::as_array).cloned(),
            on.map(|triggers| triggers.iter().map(|t| json!(t)).collect()),
            "{name}"
        );
    }
}

fn request() -> Message {
    Message::decode(
        include_bytes!("../../../contracts/lander/req.lander.land.v1.examples/ok/coordinator.json"),
        Place::new("REQ", 3),
    )
    .unwrap()
}
fn intake() -> hgl_ai_kit::Time {
    parse_stamp("20261218T201000Z").unwrap()
}
fn queue() -> Queue {
    let mut value: Value = serde_json::from_str(include_str!(
        "../../../contracts/lander/doc.lander.queue.v1.examples/ok/two-asks.json"
    ))
    .unwrap();
    let mut queue = Queue::new("hgl-ai").unwrap();
    for (i, a) in read_document("hgl-ai", &value).unwrap().iter().enumerate() {
        let mut m = request();
        m.place.seq = i as u64 + 1;
        m.env.id = a.request.clone();
        m.env.about = Some(a.about());
        queue.apply(&m, a.asked_at).unwrap();
    }
    value["accepted"] = json!(queue)["accepted"].take();
    value["through"] = json!(2);
    value["dropping"] = Value::Null;
    Queue::restore("hgl-ai", &value).unwrap()
}

#[test]
fn pending_matches_the_fold_at_a_scripted_time() {
    let queue = queue();
    let expected: Value = serde_json::from_str(include_str!(
        "../../../contracts/lander/cmd.lander.pending.v1.examples/ok/two-asks.json"
    ))
    .unwrap();
    assert_eq!(
        json!(queue.pending(parse_stamp("20261218T204000Z").unwrap(), OVERDUE)),
        expected["result"]
    );
    let at = queue.pending(parse_stamp("20261218T203000Z").unwrap(), OVERDUE);
    assert!(!at[0].overdue);
    assert!(
        at[0]
            .line()
            .ends_with("age 30m (request land-2410-1, revision 3) under way")
    );
    let later = queue.pending(parse_stamp("20261219T231500Z").unwrap(), OVERDUE);
    assert!(
        later[1]
            .line()
            .ends_with("age 1d 3h (request land-2376-4, revision 1) overdue")
    );
}

#[test]
fn withdrawal_matches_the_original_request_even_after_a_retry() {
    let mut q = queue();
    let drop: Value = serde_json::from_str(include_str!(
        "../../../contracts/lander/override.lander.v1.examples/ok/drop.json"
    ))
    .unwrap();
    let item = &drop["body"]["item"];
    q.withdraw(item).unwrap();
    q.settle(&q.asks()[0].clone(), false).unwrap();
    let mut retry = request();
    retry.env.about = Some(queue().asks()[1].about());
    retry.env.id = "land-2376-7".into();
    q.apply(&retry, intake()).unwrap();
    let mut q = Queue::restore("hgl-ai", &json!(q)).unwrap();
    assert!(q.withdraw(item).is_err());
    assert_eq!(q.asks().len(), 2);
}

#[test]
fn several_train_members_are_public_but_only_one_push_can_be_recovered() {
    let q = queue();
    let mut public = q.document();
    public["asks"][1]["under_way"] = json!(true);
    let members = read_document("hgl-ai", &public).unwrap();
    assert_eq!(members.iter().filter(|a| a.under_way).count(), 2);

    let mut private = json!(q);
    private["asks"][1]["under_way"] = json!(true);
    assert!(Queue::restore("hgl-ai", &private).is_err());
}

#[test]
fn one_attempt_at_a_time_and_a_lost_response_freezes_the_queue() {
    let mut q = queue();
    let mut m = request();
    m.env.id = "another".into();
    let front = q.asks()[0].clone();
    let not_now = |e: anyhow::Error| e.is::<hgl_ai_lander::queue::NotNow>();
    assert!(not_now(q.apply(&m, intake()).unwrap_err()));
    // The push can end the entry of the other task, so this is not judged yet.
    let mut rebound = m.clone();
    rebound.env.about.as_mut().unwrap().issue = Some(9999);
    assert!(not_now(q.apply(&rebound, intake()).unwrap_err()));
    q.settle(&front, false).unwrap();
    assert!(!not_now(q.clone().apply(&rebound, intake()).unwrap_err()));
    q.apply(&m, intake()).unwrap();
    assert_eq!(q.asks()[0].revision, 5);
    assert_eq!(q.asks()[0].request, front.request);
    assert_eq!(q.asks()[0].asked_at, front.asked_at);
    assert!(q.begin(&front).is_err());
    // A later entry with its evidence passes one that waits.
    let mut passed = q.clone();
    let later = passed.begin(&q.asks()[1].clone()).unwrap();
    assert!(passed.begin(&q.asks()[0].clone()).is_err());
    assert_eq!(passed.settle(&later, true).unwrap(), Settlement::Landed);
    assert_eq!(passed.asks(), &q.asks()[..1]);
    q.begin(&q.asks()[0].clone()).unwrap();
    assert!(q.begin(&q.asks()[1].clone()).is_err());
    let active = q.asks()[0].clone();
    q.settle(&active, true).unwrap();
    assert!(q.settle(&active, true).is_err());
    assert_eq!(q.asks()[0].pr, 2376);
}

#[test]
fn a_push_replaces_the_ask_and_a_foreign_request_changes_nothing() {
    let mut q = queue();
    let mut m = request();
    q.settle(&q.asks()[0].clone(), false).unwrap();
    m.env.id = "new-head".into();
    m.env.about.as_mut().unwrap().head = Some("b".repeat(40));
    q.apply(&m, intake()).unwrap();
    assert_eq!(q.asks().len(), 2);
    assert_eq!(q.asks()[1].request, "new-head");
    m.place.seq += 1;
    m.env.id = "foreign".into();
    let before = q.clone();
    m.env.sender = "bridge.host-a".into();
    assert!(q.apply(&m, intake()).is_err());
    m.env.sender = "coordinator".into();
    m.env.about.as_mut().unwrap().pr = None;
    assert!(q.apply(&m, intake()).is_err());
    assert_eq!(q, before);
}

use hgl_ai_kit::{Hub, StreamState, hub::memory::MemoryHub};
use hgl_ai_lander::{builds::Want, evidence::Target};

#[tokio::test]
async fn both_build_versions_require_current_originals_for_the_build_and_run() {
    let mut built = Message::decode(
        include_bytes!("../../../contracts/builder/evt.builder.built.v2.examples/ok/gate.json"),
        Place::new("EVT", 3),
    )
    .unwrap();
    let run: Value = serde_json::from_str(include_str!(
        "../../../contracts/tester/doc.tester.run.v2.examples/ok/gate.json"
    ))
    .unwrap();
    let mut verdict = built.clone();
    verdict.place.seq = 4;
    verdict.env.id = "verdict".into();
    verdict.env.kind = "evt.tester.verdict".into();
    verdict.env.sender = "tester".into();
    verdict.env.v = 1;
    verdict.body = run.clone();
    verdict.body.as_object_mut().unwrap().remove("asked");
    verdict.body["word"] = json!("pass");
    let want = Want {
        target: Target {
            repo: "demo",
            pr: 11,
            issue: 7,
            head: run["head"].as_str().unwrap(),
            main: run["base_sha"].as_str().unwrap(),
        },
        unit: "demo",
        tree: "",
        platform: "linux-x86_64",
        build_recipe: 41,
        test_recipe: 7,
        packed: &Default::default(),
        change: None,
    };
    let mut ask: Value = serde_json::from_str(include_str!(
        "../../../contracts/builder/req.builder.run.v2.examples/ok/gate.json"
    ))
    .unwrap();
    ask["env"]["about"] = json!(built.env.about);
    for field in ["repo", "unit", "head", "id"] {
        ask["body"][field] = built.body[field].clone();
    }
    ask["body"]["issue"] = json!(11);
    ask["body"]["base"] = built.body["base_sha"].clone();
    let mut build = built.body.clone();
    build["asked"] = json!({"request":ask});
    let mut maker = build.clone();
    maker["id"] = json!("20261220-070100-abcdef");
    maker["asked"]["request"]["body"]["id"] = maker["id"].clone();
    maker["asked"]["request"]["env"]["id"] = json!("original-ask");
    let mut original = run.clone();
    original["id"] = json!("20261220-070200-abcdef");
    original["build"] = maker["id"].clone();
    original["asked"]["event"]["build"] = maker["id"].clone();
    original["asked"]["event"]["id"] = json!("original-event");
    built.body["reused"] = json!({"from":maker["id"],"host":maker["host"],"how":"pass"});
    build["reused"] = built.body["reused"].clone();
    verdict.body["reused"] = json!({"from":original["id"],"host":original["host"],"how":"pass"});
    let mut restated = run.clone();
    restated["reused"] = verdict.body["reused"].clone();
    for replaced in [0, 1] {
        let (hub, _) = MemoryHub::scripted();
        let h = hub.connect("lander");
        let mut records = vec![];
        for (who, kind, value) in [
            ("builder", "build", &maker),
            ("tester", "run", &original),
            ("builder", "build", &build),
            ("tester", "run", &restated),
        ] {
            let name = format!("doc.{who}.{kind}.{}", value["id"].as_str().unwrap());
            let writer = hub.connect(who);
            let rev = writer.doc_create(&name, value.clone()).await.unwrap();
            records.push((writer, name, rev, value.clone()));
        }
        for version in [1, 2] {
            built.env.v = version;
            assert_eq!(
                want.verdict_state(&h, &built, &verdict)
                    .await
                    .unwrap()
                    .records
                    .len(),
                4
            );
        }
        for field in [
            "head",
            "base_sha",
            "build",
            "purpose",
            "arch",
            "unit",
            "recipe_rev",
        ] {
            let mut wrong = verdict.clone();
            wrong.body[field] = json!("other");
            assert!(
                want.verdict_state(&h, &built, &wrong).await.is_err(),
                "{field}"
            );
        }
        for (writer, key, rev, value) in &mut records {
            let mut bad = value.clone();
            bad.as_object_mut().unwrap().remove("asked");
            *rev = writer.doc_update(key, bad, *rev).await.unwrap();
            assert!(want.verdict_state(&h, &built, &verdict).await.is_err());
            *rev = writer.doc_update(key, value.clone(), *rev).await.unwrap();
        }
        let (writer, key, rev, mut value) = records.swap_remove(replaced);
        value["replaced"] = json!({"by":"20261220-080000-bbbbbb","override":"fresh"});
        writer.doc_update(&key, value, rev).await.unwrap();
        assert!(want.verdict_state(&h, &built, &verdict).await.is_err());
    }
}

#[test]
fn active_drop_survives_restart_and_racing_settlement() {
    for landed in [true, false] {
        let mut q = queue();
        let front = q.asks()[0].clone();
        let mut item = json!({"repo":front.repo,"pr":front.pr,"head":front.head,"id":front.request,"at":front.revision-1});
        assert!(q.withdraw(&item).is_err());
        let mut stale = q.clone();
        item["at"] = json!(front.revision);
        assert_eq!(q.withdraw(&item).unwrap(), Withdrawal::Reconcile);
        let mut corrupt = json!(q);
        corrupt["dropping"]["revision"] = json!(front.revision + 1);
        assert!(Queue::restore(&front.repo, &corrupt).is_err());
        assert_eq!(stale.settle(&front, false).unwrap(), Settlement::Retry);
        let mut restarted = Queue::restore(&front.repo, &json!(q)).unwrap();
        assert_eq!(restarted.asks()[0], front);
        assert!(restarted.begin(&front).is_err());
        assert_eq!(
            restarted.settle(&front, landed).unwrap(),
            if landed {
                Settlement::Landed
            } else {
                Settlement::Dropped
            }
        );
        let mut after = Queue::restore(&front.repo, &json!(restarted)).unwrap();
        assert_eq!(after.asks().len(), 1);
        assert!(after.settle(&front, landed).is_err());
        assert!(after.withdraw(&item).is_err());
        assert!(after.begin(&front).is_err());
    }
}

#[tokio::test]
async fn dispatch_uses_req_order_even_with_equal_intake_or_skewed_clocks() {
    let (hub, _) = MemoryHub::scripted();
    let h = hub.connect("lander");
    let h = std::sync::Arc::new(h);
    let ttl = chrono::Duration::seconds(60);
    let mut journal = Journal::acquire(h.clone(), "hgl-ai", "first", ttl)
        .await
        .unwrap();
    let mut m = request();
    for (seq, pr, when) in [(10, 50, "20261219T120000Z"), (11, 12, "20261217T120000Z")] {
        m.env.id = format!("ask-{pr}");
        m.env.about.as_mut().unwrap().pr = Some(pr);
        m.place.seq = seq;
        m.env.time = parse_stamp(when).unwrap();
        journal.enqueue(&m, intake()).await.unwrap();
    }
    assert!(journal.release().await.unwrap());
    let next = Journal::acquire(h, "hgl-ai", "second", ttl).await.unwrap();
    let mut restarted = next.queue().clone();
    let q = restarted.clone();
    let mut inverted = json!(q);
    inverted["asks"] = q.document()["asks"].take();
    assert_eq!(inverted["asks"][0]["pr"], 12);
    assert!(Queue::restore("hgl-ai", &inverted).is_err());
    restarted.begin(&q.asks()[0]).unwrap();
    assert_eq!(restarted.asks()[0].pr, 50);
    assert_eq!(restarted.asks()[1].pr, 12);
    let doc = restarted.document();
    assert_eq!(read_document("hgl-ai", &doc).unwrap()[0].pr, 12);
    assert_eq!(doc["asks"][1]["under_way"], true);
    assert!(doc.get("through").is_none());
    assert!(Queue::restore("hgl-ai", &doc).is_err());
    let pending = restarted.pending(parse_stamp("20261218T204001Z").unwrap(), OVERDUE);
    assert_eq!(pending[0].entry.pr, 12);
    assert!(pending.iter().all(|p| p.age_seconds == 1801 && p.overdue));
    restarted
        .settle(&restarted.asks()[0].clone(), true)
        .unwrap();
    // It names the entry of the newer ask for the same head.
    m.place.seq = 9;
    m.env.id = "older".into();
    restarted.apply(&m, intake()).unwrap();
    assert_eq!(restarted.entry_of("older"), Some("ask-12"));
}

/// hgl-ai#3325: the hub gives an ask again only after its ack wait, so a newer
/// one can be taken first.
#[test]
fn an_ask_delivered_after_a_newer_one_keeps_its_place() {
    let ask = |seq: u64, pr: u64, head: &str| {
        let mut m = request();
        m.place.seq = seq;
        m.env.id = format!("ask-{seq}");
        let about = m.env.about.as_mut().unwrap();
        (about.pr, about.head) = (Some(pr), Some(head.repeat(40)));
        m
    };
    let order = |q: &Queue| -> Vec<_> { q.asks().iter().map(|a| a.request.clone()).collect() };
    let mut q = Queue::new("hgl-ai").unwrap();
    q.apply(&ask(11, 50, "a"), intake()).unwrap();
    q.apply(&ask(10, 12, "b"), intake()).unwrap();
    assert_eq!(order(&q), ["ask-10", "ask-11"]);
    assert_eq!(Queue::restore("hgl-ai", &json!(q)).unwrap(), q);
    // An older ask does not bring an older head back.
    let before = q.clone();
    let e = q.apply(&ask(9, 50, "c"), intake()).unwrap_err();
    assert!(e.to_string().ends_with("was taken: ask-11"), "{e}");
    assert!(q.apply(&ask(11, 7, "c"), intake()).is_err());
    assert_eq!(q, before);
    // Nor an entry that has left: it has the answer of that one.
    q.refuse(&q.asks()[1].clone()).unwrap();
    q.apply(&ask(8, 50, "a"), intake()).unwrap();
    assert_eq!(order(&q), ["ask-10"]);
    assert_eq!(q.entry_of("ask-8"), Some("ask-11"));
    q.apply(&ask(12, 50, "a"), intake()).unwrap();
    assert_eq!(order(&q), ["ask-10", "ask-12"]);
    assert_eq!(Queue::restore("hgl-ai", &json!(q)).unwrap(), q);
}

#[test]
fn sender_and_version_are_checked_at_intake_and_on_private_reload() {
    let mut q = Queue::new("hgl-ai").unwrap();
    let original = request();
    q.apply(&original, intake()).unwrap();
    for (key, value) in [("sender", json!("tester")), ("v", json!(2))] {
        let mut bad = original.clone();
        let mut env = json!(original.env);
        env[key] = value.clone();
        bad.env = serde_json::from_value(env).unwrap();
        bad.env.check().unwrap();
        assert!(Queue::new("hgl-ai").unwrap().apply(&bad, intake()).is_err());

        let mut state = json!(q);
        state["accepted"][&original.env.id]["fixed"][key] = value;
        assert!(Queue::restore("hgl-ai", &state).is_err());
        state["asks"] = json!([]);
        assert!(Queue::restore("hgl-ai", &state).is_err());
    }
}

/// The hub lets these ask, so an ask of each has to be taken and read again.
#[test]
fn every_sender_of_the_hubs_rights_is_taken() {
    let rights: Value = toml::from_str(include_str!("../../../contracts/lander/hub.toml")).unwrap();
    let requests = rights["request"].as_array().unwrap();
    let land = requests.iter().find(|r| r["name"] == "req.lander.land");
    let senders = land.unwrap()["senders"].as_array().unwrap();
    assert!(!senders.is_empty());
    for sender in senders {
        let mut m = request();
        m.env.sender = sender.as_str().unwrap().into();
        let mut q = Queue::new("hgl-ai").unwrap();
        q.apply(&m, intake()).unwrap();
        assert_eq!(Queue::restore("hgl-ai", &json!(q)).unwrap(), q, "{sender}");
    }
}

/// hgl-ai#3972: the owner unit asks in their place. One taken before is kept, and
/// so is the answer to it.
#[test]
fn console_and_slack_are_refused_but_their_saved_asks_stay() {
    for sender in ["console", "slack"] {
        let mut old = request();
        old.env.sender = sender.into();
        old.body = json!({"thread":"q-9c8d7e6f"});
        let mut q = Queue::new("hgl-ai").unwrap();
        let e = q.apply(&old, intake()).unwrap_err();
        assert_eq!(e.to_string(), "unauthorized Land sender");
        assert_eq!(q, Queue::new("hgl-ai").unwrap());

        let mut taken = old.clone();
        taken.env.sender = "owner".into();
        q.apply(&taken, intake()).unwrap();
        let mut state = json!(q);
        state["accepted"][&old.env.id]["fixed"]["sender"] = json!(sender);
        let mut q = Queue::restore("hgl-ai", &state).unwrap();
        let before = q.clone();
        // The hub gives it again.
        q.apply(&old, intake()).unwrap();
        assert_eq!(q, before);
        assert!(q.accepted(&old));
        let word = format!("{sender}, thread q-9c8d7e6f");
        assert_eq!(q.word(&old.env.id), Some(word));
        // A new one does not renew the entry.
        old.env.id = "another".into();
        old.place.seq += 1;
        assert!(q.apply(&old, intake()).is_err());
        assert_eq!(q, before);
        let front = q.asks()[0].clone();
        let active = q.begin(&front).unwrap();
        assert_eq!(q.settle(&active, true).unwrap(), Settlement::Landed);
        assert!(q.asks().is_empty());
    }
}

#[test]
fn zero_head_cannot_replace_a_live_ask_or_survive_a_restart() {
    let mut q = Queue::new("hgl-ai").unwrap();
    q.apply(&request(), intake()).unwrap();
    let before = q.clone();
    let zero = "0".repeat(40);
    let mut m = request();
    m.env.id = "replacement".into();
    m.place.seq = 4;
    m.env.about.as_mut().unwrap().head = Some(zero.clone());
    assert!(q.apply(&m, intake()).is_err());
    assert_eq!(q, before);
    let mut state = json!(q);
    let id = &q.asks()[0].request;
    state["asks"][0]["head"] = json!(zero);
    state["accepted"][id]["fixed"]["about"]["head"] = json!(zero);
    assert!(read_document("hgl-ai", &state).is_err());
    assert!(Queue::restore("hgl-ai", &state).is_err());
    state["asks"] = json!([]);
    assert!(Queue::restore("hgl-ai", &state).is_err());
    m.env.about.as_mut().unwrap().head = Some("b".repeat(40));
    q.apply(&m, intake()).unwrap();
    assert_eq!(q.asks()[0].request, "replacement");
    assert_eq!(Queue::restore("hgl-ai", &json!(q)).unwrap(), q);
}

#[test]
fn bad_land_bodies_cannot_change_the_front() {
    let mut m = Message::decode(
        include_bytes!(
            "../../../contracts/lander/req.lander.land.v1.examples/bad/build-not-an-id.json"
        ),
        Place::new("REQ", 4),
    )
    .unwrap();
    let mut q = Queue::new("hgl-ai").unwrap();
    q.apply(&request(), intake()).unwrap();
    let before = q.clone();
    m.env.id = "retry".into();
    for body in [
        m.body.clone(),
        Value::Null,
        json!([]),
        json!({"builds":null}),
        json!({"builds":["abcdef","ABCDEF"]}),
        json!({"builds":[1]}),
        json!({"thread":""}),
        json!({"thread":null}),
        json!({"thread":"x".repeat(129)}),
    ] {
        m.body = body;
        assert!(q.apply(&m, intake()).is_err());
        assert_eq!(q, before);
    }
    m.body = json!({"builds":["abc123"],"thread":"x".repeat(128),"future":true});
    q.apply(&m, intake()).unwrap();
    assert_eq!(q.asks()[0].revision, 2);
    m.place.seq += 1;
    m.env.id = request().env.id;
    m.env.about.as_mut().unwrap().pr = Some(5);
    assert!(q.apply(&m, intake()).is_err());
}

#[test]
fn restart_refuses_positional_records_and_duplicate_requests() {
    let state = json!(queue());
    let mut duplicate = state.clone();
    duplicate["asks"][1]["request"] = state["asks"][0]["request"].clone();
    let mut positional = state.clone();
    let a = &state["asks"][0];
    positional["asks"][0] = json!([
        a["repo"],
        a["pr"],
        a["head"],
        a["asked_at"],
        a["request"],
        a["revision"],
        true
    ]);
    for bad in [duplicate, positional, json!(["hgl-ai", state["asks"]])] {
        assert!(Queue::restore("hgl-ai", &bad).is_err());
        assert!(read_document("hgl-ai", &bad).is_err());
    }
}

#[tokio::test]
async fn nightly_selector_never_proves_a_gate_even_with_the_good_records() {
    let mut built = Message::decode(
        include_bytes!(
            "../../../contracts/builder/evt.builder.built.v1.examples/ok/gate-pass-retried.json"
        ),
        Place::new("EVT", 1),
    )
    .unwrap();
    let good = Message::decode(
        include_bytes!(
            "../../../contracts/tester/evt.tester.verdict.v1.examples/ok/gate-pass.json"
        ),
        Place::new("EVT", 2),
    )
    .unwrap();
    let bad = Message::decode(
        include_bytes!(
            "../../../contracts/tester/evt.tester.verdict.v1.examples/bad/gate-nightly-trigger.json"
        ),
        Place::new("EVT", 3),
    )
    .unwrap();
    let mut build: Value = serde_json::from_str(include_str!(
        "../../../contracts/builder/doc.builder.build.v2.examples/ok/gate-pass-replaced.json"
    ))
    .unwrap();
    let mut run: Value = serde_json::from_str(include_str!(
        "../../../contracts/tester/doc.tester.run.v1.examples/ok/release-replaced.json"
    ))
    .unwrap();
    build.as_object_mut().unwrap().remove("replaced");
    run.as_object_mut().unwrap().remove("replaced");
    built.env.id = run["asked"]["event"]["id"].as_str().unwrap().into();
    let want = Want {
        target: Target {
            repo: "hgl-ai",
            pr: 2420,
            issue: 2420,
            head: good.body["head"].as_str().unwrap(),
            main: good.body["base_sha"].as_str().unwrap(),
        },
        unit: "builder",
        tree: good.body["tree"].as_str().unwrap(),
        platform: "linux-x86_64",
        build_recipe: 41,
        test_recipe: 7,
        packed: &Default::default(),
        change: None,
    };
    let (hub, _) = MemoryHub::scripted();
    let h = hub.connect("lander");
    let test = hub.connect("tester");
    let name = format!("doc.tester.run.{}", run["id"].as_str().unwrap());
    let mut rev = test.doc_create(&name, run.clone()).await.unwrap();
    hub.connect("builder")
        .doc_create(
            &format!("doc.builder.build.{}", build["id"].as_str().unwrap()),
            build,
        )
        .await
        .unwrap();
    want.verdict_state(&h, &built, &good).await.unwrap();
    assert!(want.verdict_state(&h, &built, &bad).await.is_err());
    for path in [
        "/asked/event/worktree_trigger",
        "/asked/event/id",
        "/worktree_trigger",
    ] {
        let mut wrong = run.clone();
        wrong["worktree_trigger"] = json!("full");
        *wrong.pointer_mut(path).unwrap() = json!("nightly");
        rev = test.doc_update(&name, wrong, rev).await.unwrap();
        assert!(
            want.verdict_state(&h, &built, &good).await.is_err(),
            "{path}"
        );
    }
}

use hgl_ai_lander::journal::Journal;
use hgl_ai_lander::queue::read_pending;

const VIEW: &str = "doc.lander.queue.hgl-ai";

#[tokio::test]
async fn pending_reads_only_public_queues_and_sorts_across_repositories() -> anyhow::Result<()> {
    let (hub, clock) = MemoryHub::scripted();
    let h = hub.connect("lander");
    let reader = hub.connect("reader");
    hub.reads("reader", &["doc.lander.queue.>".into()]);
    clock.set(parse_stamp("20261218T204000Z").unwrap());
    h.doc_create(VIEW, queue().document()).await?;
    let expected: Value = serde_json::from_str(include_str!(
        "../../../contracts/lander/cmd.lander.pending.v1.examples/ok/two-asks.json"
    ))?;
    assert_eq!(
        json!(read_pending(&reader, None, OVERDUE).await?),
        expected["result"]
    );
    assert!(
        read_pending(&reader, Some("demo"), OVERDUE)
            .await?
            .is_empty()
    );
    let mut other = queue().document();
    other["repo"] = json!("a.b_c");
    other["asks"][0]["repo"] = json!("a.b_c");
    other["asks"][0]["request"] = json!("another");
    other["asks"].as_array_mut().unwrap().truncate(1);
    h.doc_create("doc.lander.queue.a_2eb_5fc", other.clone())
        .await?;
    let all = read_pending(&reader, None, OVERDUE).await?;
    assert_eq!(all.len(), 3);
    assert_eq!(all[0].entry.repo, "a.b_c");
    assert_eq!(all[0].age_seconds, 2400);
    assert_eq!(
        read_pending(&reader, Some("a.b_c"), OVERDUE).await?.len(),
        1
    );
    assert_eq!(
        json!(read_pending(&reader, Some("hgl-ai"), OVERDUE).await?),
        expected["result"]
    );
    h.doc_create("doc.lander.queue.wrong", other).await?;
    assert!(read_pending(&reader, None, OVERDUE).await.is_err());
    assert!(hub.refused_reads().is_empty());
    Ok(())
}

#[tokio::test]
async fn replay_and_restart_repair_publication_without_renewing_an_ask() -> anyhow::Result<()> {
    let (hub, clock) = MemoryHub::scripted();
    let h = std::sync::Arc::new(hub.connect("lander"));
    let ttl = chrono::Duration::seconds(30);
    let mut journal = Journal::acquire(h.clone(), "hgl-ai", "first", ttl).await?;
    hub.cut(VIEW, 0);
    assert!(journal.enqueue(&request(), intake()).await.is_err());
    let saved = journal.queue().document();
    assert_eq!(saved["asks"][0]["revision"], 1);
    assert!(read_pending(h.as_ref(), None, OVERDUE).await?.is_empty());
    journal.enqueue(&request(), intake()).await?;
    let published = h.doc_get(VIEW).await?.unwrap();
    assert_eq!(published.value, saved);
    journal.enqueue(&request(), intake()).await?;
    assert_eq!(h.doc_get(VIEW).await?.unwrap().revision, published.revision);
    let mut renewal = request();
    renewal.env.id = "new".into();
    renewal.place.seq += 1;
    hub.cut(VIEW, 0);
    assert!(journal.enqueue(&renewal, intake()).await.is_err());
    clock.advance(ttl);
    let mut next = Journal::acquire(h.clone(), "hgl-ai", "next", ttl).await?;
    assert_eq!(
        h.doc_get(VIEW).await?.unwrap().value,
        next.queue().document()
    );
    next.enqueue(&renewal, intake()).await?;
    assert_eq!(
        read_pending(h.as_ref(), None, OVERDUE).await?[0]
            .entry
            .revision,
        2
    );
    Ok(())
}

#[tokio::test]
async fn an_unreadable_dispatch_document_stays_as_it_is_and_its_bad_part_is_named()
-> anyhow::Result<()> {
    const NAME: &str = "doc.lander.dispatch.hgl-ai";
    let (hub, _) = MemoryHub::scripted();
    let h = std::sync::Arc::new(hub.connect("lander"));
    let ttl = chrono::Duration::seconds(30);
    let mut journal = Journal::acquire(h.clone(), "hgl-ai", "first", ttl).await?;
    journal.enqueue(&request(), intake()).await?;
    let queue = journal.queue().clone();
    assert!(journal.release().await?);
    let saved = h.doc_get(NAME).await?.unwrap();
    let (good, mut revision) = (saved.value, saved.revision);

    let mut cases = Vec::new();
    for shape in [json!(null), json!([]), json!("text"), json!(7)] {
        cases.push((shape, "it is not an object".to_owned()));
    }
    for (name, bad) in [
        ("repo", json!("other")),
        ("asks", json!({})),
        ("through", json!(99)),
        ("accepted", json!([])),
        ("dropping", json!(7)),
        ("attempt", json!({"state":"Landed"})),
        ("refusal", json!(7)),
        ("drops", json!("text")),
        ("dropped", json!(7)),
        ("ends", json!([])),
        ("fences", json!([{"pr":"36"}])),
        ("counted", json!({})),
        ("renewed", json!(7)),
        ("untold", json!("other")),
        ("_lease", json!(7)),
    ] {
        let mut value = good.clone();
        value[name] = bad;
        cases.push((value, format!("part `{name}`: ")));
    }
    for (value, part) in cases {
        revision = h.doc_update(NAME, value.clone(), revision).await?;
        let want = format!("{NAME} at revision {} cannot be read: {part}", revision.0);
        for holder in ["second", "third"] {
            let taken = Journal::acquire(h.clone(), "hgl-ai", holder, ttl).await;
            let Err(why) = taken else {
                panic!("taken: {want}")
            };
            let why = why.to_string();
            assert!(why.starts_with(&want), "{why}");
            let now = h.doc_get(NAME).await?.unwrap();
            assert_eq!((now.revision, &now.value), (revision, &value));
        }
    }

    h.doc_update(NAME, good, revision).await?;
    let next = Journal::acquire(h.clone(), "hgl-ai", "next", ttl).await?;
    assert_eq!(next.queue(), &queue);
    Ok(())
}

#[tokio::test]
async fn takeover_fences_a_delayed_public_write() -> anyhow::Result<()> {
    let (hub, clock) = MemoryHub::scripted();
    let h = std::sync::Arc::new(hub.connect("lander"));
    let ttl = chrono::Duration::seconds(30);
    let mut first = Journal::acquire(h.clone(), "hgl-ai", "first", ttl).await?;
    first.enqueue(&request(), intake()).await?;
    let gate = hub.gate(&format!("put:{VIEW}"));
    let mut m = request();
    m.env.id = "renewal".into();
    m.place.seq += 1;
    let delayed = first.enqueue(&m, intake());
    tokio::pin!(delayed);
    tokio::select! {
        result = &mut delayed => panic!("missed public write {result:?}"),
        () = gate.reached() => {}
    }
    clock.advance(ttl);
    let mut next = Journal::acquire(h.clone(), "hgl-ai", "second", ttl).await?;
    let ask = &next.queue().asks()[0];
    assert_eq!(ask.revision, 2);
    let item = json!({"repo":ask.repo,"pr":ask.pr,"head":ask.head,"id":ask.request,"at":2});
    next.withdraw(&item).await?;
    gate.open();
    assert!(delayed.await.is_err());
    assert!(read_pending(h.as_ref(), None, OVERDUE).await?.is_empty());
    let before = h.doc_get(VIEW).await?.unwrap();
    clock.advance(ttl);
    let _third = Journal::acquire(h.clone(), "hgl-ai", "third", ttl).await?;
    let after = h.doc_get(VIEW).await?.unwrap();
    assert_eq!(before.value, after.value);
    assert_ne!(before.revision, after.revision);
    let private = "doc.lander.dispatch.hgl-ai";
    h.doc_delete(private, h.doc_get(private).await?.unwrap().revision)
        .await?;
    assert!(Journal::acquire(h, "hgl-ai", "fourth", ttl).await.is_err());
    Ok(())
}

/// The lander writes no such names: each is reported, and ends no ask that is open.
#[tokio::test]
async fn an_owed_name_that_the_lander_never_writes_refuses_no_ask() -> anyhow::Result<()> {
    for spare in ["0", "01", "100"] {
        let (hub, _clock) = MemoryHub::scripted();
        let h = std::sync::Arc::new(hub.connect("lander"));
        let ttl = chrono::Duration::seconds(30);
        let mut journal = Journal::acquire(h.clone(), "hgl-ai", "first", ttl).await?;
        journal.enqueue(&request(), intake()).await?;
        let asks = journal.queue().asks().to_vec();
        let ask = &asks[0];
        let bad = format!("doc.lander.owed.hgl-ai.{}.{spare}", ask.request);
        let target = json!({"pr":ask.pr,"head":ask.head,"issue":ask.issue});
        h.doc_create(&bad, target).await?;
        let why = journal.state_owed().await?;
        assert!(why.is_some_and(|why| why.contains(&bad)), "{spare}");
        assert_eq!(journal.queue().asks(), asks, "{spare}");
        assert!(h.doc_get(&bad).await?.is_some(), "{spare}");
        let events = hub.stored();
        let mut events = events.iter().filter_map(|s| s.decode().ok());
        assert!(!events.any(|m| m.env.kind == "evt.lander.refused"));
    }
    Ok(())
}

/// The refusals that are owed can take longer than a lease. One whose key names no request is
/// reported, and the next is stated all the same.
#[tokio::test]
async fn stating_what_is_owed_keeps_the_lease_and_passes_a_bad_document() -> anyhow::Result<()> {
    const DISPATCH: &str = "doc.lander.dispatch.hgl-ai";
    const BAD: &str = "doc.lander.owed.hgl-ai.bad.id";
    const OWED: &str = "doc.lander.owed.hgl-ai.land-1";
    let (hub, clock) = MemoryHub::scripted();
    let h = std::sync::Arc::new(hub.connect("lander"));
    let ttl = chrono::Duration::seconds(30);
    let mut journal = Journal::acquire(h.clone(), "hgl-ai", "first", ttl).await?;
    h.doc_create(BAD, json!({"pr":1})).await?;
    let target = json!({"pr":1,"head":"d".repeat(40),"issue":null});
    h.doc_create(OWED, target).await?;

    let saves = |hub: &MemoryHub| hub.writes().iter().filter(|w| w.name == DISPATCH).count();
    let before = saves(&hub);
    let gate = hub.gate("create:doc.lander.lost.hgl-ai.land-1");
    let why = {
        let stating = journal.state_owed();
        tokio::pin!(stating);
        tokio::select! {
            done = &mut stating => panic!("no mark: {done:?}"),
            () = gate.reached() => {}
        }
        clock.advance(chrono::Duration::seconds(20));
        tokio::select! {
            done = &mut stating => panic!("done behind the gate: {done:?}"),
            () = hub.until(|hub| saves(hub) > before) => {}
        }
        gate.open();
        stating.await?
    };
    assert!(why.is_some_and(|why| why.contains(BAD)));
    assert!(h.doc_get(OWED).await?.is_none());
    let events = hub.stored();
    let told = events.iter().filter_map(|s| s.decode().ok());
    let told = told.filter(|m| m.env.kind == "evt.lander.refused");
    assert_eq!(told.count(), 1);
    // More than one lease after it was taken.
    clock.advance(chrono::Duration::seconds(20));
    journal.refresh().await?;
    Ok(())
}

#[tokio::test]
async fn lease_takeover_preserves_task_and_fences_an_old_holder() -> anyhow::Result<()> {
    let (hub, clock) = MemoryHub::scripted();
    let h = std::sync::Arc::new(hub.connect("lander"));
    let ttl = chrono::Duration::seconds(60);
    let mut first = Journal::acquire(h.clone(), "demo", "first", ttl).await?;
    assert!(
        Journal::acquire(h.clone(), "demo", "second", ttl)
            .await
            .is_err()
    );
    let mut m = Message::decode(
        include_bytes!(
            "../../../contracts/lander/req.lander.land.v1.examples/ok/coordinator-task.json"
        ),
        Place::new("REQ", 7),
    )
    .unwrap();
    let time = parse_stamp("20261219T101300Z").unwrap();
    first.enqueue(&m, time).await?;
    let original = m.clone();
    let expected: Value = serde_json::from_str(include_str!(
        "../../../contracts/lander/doc.lander.queue.v1.examples/ok/coordinator-task.json"
    ))?;
    assert_eq!(first.queue().document(), expected);
    clock.advance(ttl);
    let mut second = Journal::acquire(h, "demo", "second", ttl).await?;
    let ask = &second.queue().asks()[0];
    assert_eq!(ask.task(), 12);
    assert_eq!(ask.about(), m.env.about.clone().unwrap());
    let item = json!({"repo":"demo","pr":34,"head":ask.head,"id":ask.request,"at":1});
    assert!(first.withdraw(&item).await.is_err());
    assert!(first.refresh().await.is_err());
    assert!(!first.release().await?);
    m.env.id = "again".into();
    m.place.seq += 1;
    for issue in [None, Some(34), Some(13), Some(0)] {
        m.env.about.as_mut().unwrap().issue = issue;
        assert!(second.enqueue(&m, time).await.is_err());
    }
    for invalid in [json!(0), json!(null), json!(34)] {
        let mut bad = expected.clone();
        bad["asks"][0]["issue"] = invalid;
        assert!(read_document("demo", &bad).is_err());
    }
    assert_eq!(second.queue().document(), expected);
    assert_eq!(second.withdraw(&item).await?, Withdrawal::Removed);
    second.enqueue(&original, time).await?;
    assert!(second.queue().asks().is_empty());
    m.env.about.as_mut().unwrap().issue = Some(34);
    second.enqueue(&m, time).await?;
    assert_eq!(second.queue().asks()[0].task(), 34);
    assert!(second.queue().document()["asks"][0].get("issue").is_none());
    Ok(())
}

#[tokio::test]
async fn retained_request_after_save_before_ack_replays_the_same_decision() -> anyhow::Result<()> {
    use futures::StreamExt;
    use hgl_ai_kit::{Clock, Draft};
    use std::sync::Arc;

    let (hub, clock) = MemoryHub::scripted();
    hub.rights(&toml::from_str(include_str!(
        "../../../contracts/lander/hub.toml"
    ))?);
    clock.set(intake());
    let h = Arc::new(hub.connect("lander"));
    let sender = hub.connect("coordinator");
    let ttl = chrono::Duration::seconds(30);
    let mut first = Journal::acquire(h.clone(), "hgl-ai", "first", ttl).await?;
    let mut requests = h.requests("lander").await?;
    // A second request for the same head renews the queue entry but keeps
    // the initial request id and intake, even after a process restart.
    let ask = |id: &str| {
        Draft::new("req.lander.land", request().body)
            .id(id)
            .about(request().env.about.unwrap())
    };
    let until = intake() + chrono::Duration::minutes(5);
    let initial = tokio::select! {
        r=sender.request(ask("initial"),until)=>panic!("ended before delivery {r:?}"),
        d=requests.next()=>d.unwrap()?,
    };
    first
        .enqueue(initial.message.as_ref().unwrap(), intake())
        .await?;
    initial.ack().await?;
    clock.advance(chrono::Duration::seconds(7));
    let renewed = clock.now();
    let delivery = tokio::select! {
        r=sender.request(ask("renew"),until)=>panic!("ended before delivery {r:?}"),
        d=requests.next()=>d.unwrap()?,
    };
    let m = delivery.message.as_ref().unwrap();
    first.enqueue(m, renewed).await?;
    let saved = first.queue().clone();
    let front = &saved.asks()[0];
    assert_eq!(front.request, "initial");
    assert_eq!(front.revision, 2);
    assert_eq!(front.asked_at, intake());
    assert!(
        !saved
            .document()
            .as_object()
            .unwrap()
            .contains_key("accepted")
    );

    drop(requests);
    clock.advance(ttl);
    let mut next = Journal::acquire(h.clone(), "hgl-ai", "next", ttl).await?;
    assert!(first.enqueue(m, renewed).await.is_err());
    // A retry before acknowledgment joins the still retained record.
    sender.request(ask("renew"), clock.now()).await?;
    hub.redeliver(&m.place);
    let mut reopened = h.requests("lander").await?;
    let again = reopened.next().await.unwrap()?;
    assert_eq!(again.delivered, 2);
    let replay = again.message.as_ref().unwrap();
    assert_eq!(replay, m);
    assert_eq!(next.queue(), &saved);
    next.enqueue(initial.message.as_ref().unwrap(), intake())
        .await?;
    let mut conflict = replay.clone();
    conflict.body = json!({"thread":"conflict"});
    assert!(next.enqueue(&conflict, renewed).await.is_err());
    assert!(next.enqueue(replay, clock.now()).await.is_err());
    next.enqueue(replay, renewed).await?;
    assert_eq!(next.queue(), &saved);
    again.ack().await?;
    // An acknowledgment releases the retained REQ. A retry now has a new
    // reply address, sender time, intake and sequence, but the same effect.
    clock.advance(chrono::Duration::seconds(1));
    let renewal = tokio::select! {
        r=sender.request(ask("renew"),until)=>panic!("ended before delivery {r:?}"),
        d=reopened.next()=>d.unwrap()?,
    };
    let retry = renewal.message.as_ref().unwrap();
    assert!(retry.place.seq > replay.place.seq);
    assert_ne!(retry.env.reply, replay.env.reply);
    next.enqueue(retry, clock.now()).await?;
    assert_eq!(next.queue(), &saved);
    renewal.ack().await?;
    let later = tokio::select! {
        r=sender.request(ask("fresh"),until)=>panic!("ended before delivery {r:?}"),
        d=reopened.next()=>d.unwrap()?,
    };
    let fresh = later.message.as_ref().unwrap();
    assert_eq!(fresh.env.id, "fresh");
    assert!(fresh.place.seq > replay.place.seq);
    next.enqueue(fresh, clock.now()).await?;
    later.ack().await?;
    assert_eq!(next.queue().asks()[0].revision, 3);
    let item = json!({"repo":front.repo,"pr":front.pr,"head":front.head,"id":front.request,"at":3});
    assert_eq!(next.withdraw(&item).await?, Withdrawal::Removed);
    assert!(next.release().await?);
    let mut restarted = Journal::acquire(h, "hgl-ai", "third", ttl).await?;
    clock.advance(chrono::Duration::seconds(1));
    for id in ["initial", "renew", "fresh"] {
        let after_drop = tokio::select! {
            r=sender.request(ask(id),until)=>panic!("ended before delivery {r:?}"),
            d=reopened.next()=>d.unwrap()?,
        };
        let msg = after_drop.message.as_ref().unwrap();
        assert!(msg.place.seq > fresh.place.seq);
        let mut conflict = msg.clone();
        conflict.body = json!({});
        assert!(restarted.enqueue(&conflict, clock.now()).await.is_err());
        conflict = msg.clone();
        conflict.env.about.as_mut().unwrap().issue = Some(55);
        assert!(restarted.enqueue(&conflict, clock.now()).await.is_err());
        restarted.enqueue(msg, clock.now()).await?;
        after_drop.ack().await?;
        assert!(restarted.queue().asks().is_empty());
        assert!(restarted.withdraw(&item).await.is_err());
    }
    Ok(())
}

#[tokio::test]
async fn lost_reply_after_ack_and_drop_cannot_restore_revision_one() -> anyhow::Result<()> {
    use futures::StreamExt;
    use hgl_ai_kit::{Clock, Draft};
    use std::sync::Arc;
    let (hub, clock) = MemoryHub::scripted();
    hub.rights(&toml::from_str(include_str!(
        "../../../contracts/lander/hub.toml"
    ))?);
    let h = Arc::new(hub.connect("lander"));
    let sender = hub.connect("coordinator");
    let mut requests = h.requests("lander").await?;
    let ttl = chrono::Duration::seconds(30);
    let m = request();
    let ask = Draft::new(m.env.kind, m.body)
        .id(m.env.id)
        .about(m.env.about.unwrap());
    let receive = async |requests: &mut hgl_ai_kit::Deliveries| {
        tokio::select! {
            r=sender.request(ask.clone(),clock.now()+ttl)=>panic!("ended before delivery {r:?}"),
            d=requests.next()=>d.unwrap().unwrap(),
        }
    };
    let mut first = Journal::acquire(h.clone(), "hgl-ai", "first", ttl).await?;
    let a = receive(&mut requests).await;
    let initial = a.message.as_ref().unwrap();
    first.enqueue(initial, clock.now()).await?;
    a.ack().await?;
    let front = &first.queue().asks()[0];
    let item = json!({"repo":front.repo,"pr":front.pr,"head":front.head,"id":front.request,"at":1});
    assert_eq!(first.withdraw(&item).await?, Withdrawal::Removed);
    assert!(first.release().await?);
    clock.advance(ttl);
    let mut restarted = Journal::acquire(h, "hgl-ai", "second", ttl).await?;
    let before = restarted.queue().clone();
    let retry = receive(&mut requests).await;
    let second = retry.message.as_ref().unwrap();
    assert!(second.place.seq > initial.place.seq);
    assert_ne!(second.env.time, initial.env.time);
    let writes = hub.writes().len();
    restarted.enqueue(second, clock.now()).await?;
    retry.ack().await?;
    assert_eq!(hub.writes().len(), writes);
    assert_eq!(restarted.queue(), &before);
    assert!(restarted.withdraw(&item).await.is_err());
    Ok(())
}

#[test]
fn saved_targets_allow_only_positive_numbers_even_for_spent_ids() {
    let mut q = Queue::new("hgl-ai").unwrap();
    let original = request();
    q.apply(&original, intake()).unwrap();
    let mut state = json!(q);
    let about = &mut state["accepted"][&original.env.id]["fixed"]["about"];
    assert!(about.get("issue").is_none());
    for active in [true, false] {
        if !active {
            state["asks"] = json!([]);
        }
        Queue::restore("hgl-ai", &state).unwrap();
        for field in ["pr", "issue"] {
            for bad in [json!("12"), json!(0), json!(-1), json!(1.0), Value::Null] {
                let mut invalid = state.clone();
                invalid["accepted"][&original.env.id]["fixed"]["about"][field] = bad;
                assert!(
                    Queue::restore("hgl-ai", &invalid).is_err(),
                    "{field} {active}"
                );
            }
        }
    }
}

#[test]
fn an_id_reused_for_another_head_is_not_the_accepted_ask() {
    let mut q = Queue::new("hgl-ai").unwrap();
    let first = request();
    q.apply(&first, intake()).unwrap();
    let mut other = first.clone();
    other.place.seq += 1;
    other.env.about.as_mut().unwrap().head = Some("e".repeat(40));
    assert!(q.apply(&other, intake()).is_err());
    assert!(q.accepted(&first) && !q.accepted(&other));
}

/// #3389: an ask for a head that has an entry joins it, and the queue still
/// says which one after a restart and after that entry has left.
#[test]
fn a_joined_ask_keeps_the_entry_it_joined() {
    let mut q = Queue::new("hgl-ai").unwrap();
    let first = request();
    q.apply(&first, intake()).unwrap();
    let mut later = first.clone();
    later.place.seq += 1;
    later.env.id = "later".into();
    q.apply(&later, intake()).unwrap();
    q.begin(&q.asks()[0].clone()).unwrap();
    q.settle(&q.asks()[0].clone(), true).unwrap();
    assert!(q.asks().is_empty());
    let q = Queue::restore("hgl-ai", &json!(q)).unwrap();
    let own = first.env.id.as_str();
    assert_eq!(q.entry_of(own), Some(own));
    assert_eq!(q.entry_of("later"), Some(own));
    assert_eq!(q.entry_of("unknown"), None);
    for bad in ["later", "unknown"] {
        let mut state = json!(q);
        state["accepted"]["later"]["joined"] = json!(bad);
        assert!(Queue::restore("hgl-ai", &state).is_err(), "{bad}");
    }
}

const DISPATCH: &str = "doc.lander.dispatch.hgl-ai";

fn ask(seq: u64, id: &str, pr: u64, head: &str) -> Message {
    let mut m = request();
    m.place.seq = seq;
    m.env.id = id.into();
    let about = m.env.about.as_mut().unwrap();
    (about.pr, about.head) = (Some(pr), Some(head.repeat(40)));
    m
}

fn front(journal: &Journal) -> Value {
    let a = &journal.queue().asks()[0];
    json!({"repo":a.repo,"pr":a.pr,"head":a.head,"id":a.request,"at":a.revision})
}

/// hgl-ai#3776
#[tokio::test]
async fn settled_asks_leave_the_dispatch_document_and_stay_spent() -> anyhow::Result<()> {
    const ASKS: u64 = 200;
    let (hub, _) = MemoryHub::scripted();
    let h = std::sync::Arc::new(hub.connect("lander"));
    let ttl = chrono::Duration::seconds(60);
    let mut first = Journal::acquire(h.clone(), "hgl-ai", "first", ttl).await?;
    for n in 1..=ASKS {
        // Two asks for one head. The second joins the entry of the first.
        let own = ask(2 * n, &format!("own-{n}"), n, "a");
        let joined = ask(2 * n + 1, &format!("joined-{n}"), n, "a");
        first.enqueue(&own, intake()).await?;
        first.enqueue(&joined, intake()).await?;
        first.withdraw(&front(&first)).await?;
    }
    let most = |hub: &MemoryHub| {
        let writes = hub.writes().into_iter().filter(|w| w.name == DISPATCH);
        let held = writes.filter_map(|w| Some(w.value["accepted"].as_object()?.len()));
        held.max().unwrap()
    };
    // The open one, the one that joined it, and the last pair before them.
    assert!(most(&hub) <= 4, "{}", most(&hub));
    assert!(first.release().await?);

    let mut next = Journal::acquire(h.clone(), "hgl-ai", "next", ttl).await?;
    let before = next.queue().clone();
    let writes = hub.writes().len();
    for n in [1, ASKS / 2, ASKS] {
        for (seq, id) in [
            (2 * n, format!("own-{n}")),
            (2 * n + 1, format!("joined-{n}")),
        ] {
            // The hub gives it again, at its place or at a new one.
            let mut again = ask(seq, &id, n, "a");
            next.enqueue(&again, intake()).await?;
            again.place.seq = 10 * ASKS;
            next.enqueue(&again, intake()).await?;
            assert_eq!(next.taken(&again).await?, Some(format!("own-{n}")));
            // The id is spent: no other request can have it.
            let other = ask(10 * ASKS, &id, n, "b");
            let e = next.enqueue(&other, intake()).await.unwrap_err();
            assert_eq!(e.to_string(), "Land ID names another request");
            assert_eq!(next.taken(&other).await?, None);
        }
    }
    // Its place is spent too: only the original can come from there.
    for seq in [2, ASKS, 2 * ASKS] {
        let e = next.enqueue(&ask(seq, "new", 900, "a"), intake()).await;
        assert_eq!(e.unwrap_err().to_string(), "conflicting REQ delivery");
        let again = ask(seq, "joined-1", 1, "a");
        assert!(next.enqueue(&again, intake()).await.is_err());
    }
    assert_eq!(next.queue(), &before);
    assert_eq!(hub.writes().len(), writes);
    Ok(())
}

/// The newest ask of a pull request says which head is wanted, also when it is
/// spent and an older one comes after it.
#[tokio::test]
async fn an_older_ask_finds_a_newer_one_that_is_spent() -> anyhow::Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let h = std::sync::Arc::new(hub.connect("lander"));
    let ttl = chrono::Duration::seconds(60);
    let mut journal = Journal::acquire(h.clone(), "hgl-ai", "first", ttl).await?;
    for (seq, id, pr) in [(10, "newer", 50), (11, "other", 51), (12, "last", 52)] {
        journal.enqueue(&ask(seq, id, pr, "a"), intake()).await?;
        journal.withdraw(&front(&journal)).await?;
    }
    let held = |j: &Journal, id: &str| json!(j.queue())["accepted"].get(id).is_some();
    assert!(!held(&journal, "newer"));
    let stale = ask(8, "stale", 50, "b");
    let e = journal.enqueue(&stale, intake()).await.unwrap_err();
    assert!(e.to_string().ends_with("was taken: newer"), "{e}");
    let older = ask(9, "older", 50, "a");
    journal.enqueue(&older, intake()).await?;
    assert!(journal.queue().asks().is_empty());
    // It joined an entry that is not in the document any more.
    assert!(held(&journal, "older"));
    assert!(journal.release().await?);
    let mut journal = Journal::acquire(h.clone(), "hgl-ai", "next", ttl).await?;
    assert_eq!(journal.taken(&older).await?.as_deref(), Some("newer"));
    // Once it is spent too, the newest is still the newest.
    journal.enqueue(&ask(13, "more", 53, "a"), intake()).await?;
    assert!(!held(&journal, "older"));
    assert_eq!(journal.taken(&older).await?.as_deref(), Some("newer"));
    let e = journal.enqueue(&stale, intake()).await.unwrap_err();
    assert!(e.to_string().ends_with("was taken: newer"), "{e}");
    Ok(())
}

/// hgl-ai#3972: the owner's ask joined the coordinator's entry. Its thread stays
/// as long as the entry does.
#[tokio::test]
async fn the_owners_word_stays_with_the_entry_that_it_joined() -> anyhow::Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let h = std::sync::Arc::new(hub.connect("lander"));
    let ttl = chrono::Duration::seconds(60);
    let mut first = Journal::acquire(h.clone(), "hgl-ai", "first", ttl).await?;
    first.enqueue(&ask(1, "own", 1, "a"), intake()).await?;
    assert_eq!(first.queue().word("own"), None);
    let mut word = ask(2, "word", 1, "a");
    word.env.sender = "owner".into();
    word.body = json!({"thread":"q-9c8d7e6f"});
    first.enqueue(&word, intake()).await?;
    for n in 3..=6 {
        let more = ask(n, &format!("more-{n}"), 1, "a");
        first.enqueue(&more, intake()).await?;
    }
    assert!(first.release().await?);
    let mut next = Journal::acquire(h, "hgl-ai", "next", ttl).await?;
    let said = next.queue().word("own");
    assert_eq!(said.as_deref(), Some("owner, thread q-9c8d7e6f"));
    // It goes with the entry.
    next.withdraw(&front(&next)).await?;
    next.enqueue(&ask(7, "last", 2, "a"), intake()).await?;
    assert_eq!(next.queue().word("own"), None);
    assert_eq!(next.taken(&word).await?, Some("own".into()));
    Ok(())
}

/// A document from before hgl-ai#3776 has every ask. A stop between the two
/// kinds of write loses none.
#[tokio::test]
async fn an_old_dispatch_document_gets_smaller_with_each_write() -> anyhow::Result<()> {
    let mut old = Queue::new("hgl-ai")?;
    for n in 1..=100 {
        old.apply(&ask(n, &format!("ask-{n}"), n, "a"), intake())?;
        old.refuse(&old.asks()[0].clone())?;
    }
    let mut value = json!(old);
    value["attempt"] = Value::Null;
    let (hub, clock) = MemoryHub::scripted();
    let h = std::sync::Arc::new(hub.connect("lander"));
    let ttl = chrono::Duration::seconds(60);
    h.doc_create(DISPATCH, value).await?;
    let mut first = Journal::acquire(h.clone(), "hgl-ai", "first", ttl).await?;
    assert_eq!(first.queue(), &old);
    let new = ask(101, "ask-101", 101, "a");
    // The spent ones are written, the queue without them is not.
    hub.cut(DISPATCH, 0);
    assert!(first.enqueue(&new, intake()).await.is_err());
    clock.advance(ttl);
    let mut next = Journal::acquire(h.clone(), "hgl-ai", "next", ttl).await?;
    assert_eq!(next.queue(), &old);
    // It was not saved, so it is not spent.
    assert_eq!(next.taken(&new).await?, None);
    next.enqueue(&new, intake()).await?;
    let held = |j: &Journal| json!(j.queue())["accepted"].as_object().unwrap().len();
    assert_eq!(held(&next), 100 - 32 + 1);
    // What is left there and what has moved are both known.
    for (n, left) in [(102, 38), (103, 7), (104, 4)] {
        let more = ask(n, &format!("ask-{n}"), n, "a");
        next.enqueue(&more, intake()).await?;
        assert_eq!(held(&next), left);
        for n in [1, 32, 33, 100] {
            let id = format!("ask-{n}");
            assert_eq!(next.taken(&ask(n, &id, n, "a")).await?, Some(id));
        }
        assert!(next.release().await?);
        next = Journal::acquire(h.clone(), "hgl-ai", "again", ttl).await?;
    }
    for n in 1..=100 {
        let id = format!("ask-{n}");
        let spent = ask(n, &id, n, "a");
        assert_eq!(next.taken(&spent).await?, Some(id));
        next.enqueue(&spent, intake()).await?;
    }
    assert_eq!(next.queue().asks().len(), 4);
    Ok(())
}

#[tokio::test]
async fn dispatch_compaction_honors_the_configured_batch_size() -> anyhow::Result<()> {
    let mut old = Queue::new("hgl-ai")?;
    let mut drops = Vec::new();
    let mut fences = Vec::new();
    for n in 1..=10 {
        old.apply(&ask(n, &format!("ask-{n}"), n, "a"), intake())?;
        if n <= 5 {
            let entry = json!(old.asks()[0]);
            drops.push(json!({"by": format!("drop-{n}"), "ask": entry}));
            fences.push(json!({
                "pr": n,
                "task": n,
                "head": format!("{n:040x}"),
                "after": n
            }));
        }
        old.refuse(&old.asks()[0].clone())?;
    }
    let mut value = json!(old);
    value["attempt"] = Value::Null;
    value["drops"] = json!(drops);
    value["fences"] = json!(fences);
    let (hub, _) = MemoryHub::scripted();
    let h = std::sync::Arc::new(hub.connect("lander"));
    let ttl = chrono::Duration::seconds(60);
    h.doc_create(DISPATCH, value).await?;
    let mut journal = Journal::acquire(h.clone(), "hgl-ai", "first", ttl).await?;
    journal.compact_batch(2);
    let counts = async || -> anyhow::Result<(usize, usize, usize)> {
        let doc = h.doc_get(DISPATCH).await?.unwrap().value;
        let accepted = doc["accepted"].as_object().map_or(0, |m| m.len());
        let fences = doc["fences"].as_array().map_or(0, Vec::len);
        let drops = doc["drops"].as_array().map_or(0, Vec::len);
        Ok((accepted, fences, drops))
    };
    journal
        .enqueue(&ask(11, "ask-11", 11, "a"), intake())
        .await?;
    assert_eq!(counts().await?, (10 - 2 + 1, 3, 3));
    journal
        .enqueue(&ask(12, "ask-12", 12, "a"), intake())
        .await?;
    assert_eq!(counts().await?, (9 - 2 + 1, 1, 1));
    journal.compact_batch(10);
    journal
        .enqueue(&ask(13, "ask-13", 13, "a"), intake())
        .await?;
    assert_eq!(counts().await?, (3, 0, 0));
    let made = h.stream_state("evt.>").await?.created;
    for n in 1..=5 {
        assert!(journal.dropped_by(&format!("drop-{n}")).await?.is_some());
        assert_eq!(
            journal.dropped_at(n, n, &format!("{n:040x}"), made).await?,
            Some(n)
        );
    }
    Ok(())
}

#[tokio::test]
async fn the_fences_of_dropped_heads_leave_the_dispatch_document() -> anyhow::Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let h = std::sync::Arc::new(hub.connect("lander"));
    let ttl = chrono::Duration::seconds(60);
    let mut journal = Journal::acquire(h.clone(), "hgl-ai", "first", ttl).await?;
    let head = |n: u64| format!("{n:040x}");
    let mut drops = Vec::new();
    let evt = h.stream_state("evt.>").await?;
    let made = evt.created;
    let at = |created, last| StreamState {
        created,
        last,
        ..evt.clone()
    };
    // The last drop is of the first head again.
    for (seq, n) in (1..=60).chain([1]).enumerate() {
        let seq = seq as u64 + 1;
        let mut m = ask(seq, &format!("ask-{seq}"), 50, "a");
        m.env.about.as_mut().unwrap().head = Some(head(n));
        journal.enqueue(&m, intake()).await?;
        let item = front(&journal);
        let by = format!("drop-{seq}");
        assert!(
            journal
                .drop_ask(&by, &item, &at(made, 1000 + seq), &|| Ok(()))
                .await?
                .is_some()
        );
        drops.push((n, 1000 + seq));
    }
    let writes = hub.writes().into_iter().filter(|w| w.name == DISPATCH);
    let held = writes.filter_map(|w| Some(w.value["fences"].as_array()?.len()));
    assert!(held.max().unwrap() <= 2);
    let writes = hub.writes().into_iter().filter(|w| w.name == DISPATCH);
    let held = writes.filter_map(|w| Some(w.value["drops"].as_array()?.len()));
    assert!(held.max().unwrap() <= 2);
    // One more write moves the last of them.
    journal.enqueue(&ask(90, "more", 51, "a"), intake()).await?;
    assert!(journal.release().await?);
    let mut journal = Journal::acquire(h.clone(), "hgl-ai", "next", ttl).await?;
    // Each drop still has its own answer.
    for seq in 1..=drops.len() {
        let by = format!("drop-{seq}");
        let (ask, action) = journal
            .drop_ask(&by, &json!({}), &evt, &|| Ok(()))
            .await?
            .unwrap();
        assert_eq!(ask.request, format!("ask-{seq}"));
        assert_eq!(action, Withdrawal::Removed);
        let read = Journal::dropped(h.as_ref(), "hgl-ai", &by).await?;
        assert_eq!(read, Some((ask, Value::Null)));
    }
    assert_eq!(
        journal
            .drop_ask("drop-0", &json!({}), &evt, &|| Ok(()))
            .await?,
        None
    );
    for (n, after) in drops.into_iter().skip(1) {
        assert_eq!(
            journal.dropped_at(50, 50, &head(n), made).await?,
            Some(after)
        );
        assert_eq!(journal.dropped_at(51, 50, &head(n), made).await?, None);
        assert_eq!(journal.dropped_at(50, 51, &head(n), made).await?, None);
    }
    assert_eq!(journal.dropped_at(50, 50, &head(61), made).await?, None);
    // EVT made again: each of those is from before all of it, and a drop in it
    // is the newer one at a lower place (#3257).
    let again = made + chrono::Duration::seconds(1);
    let first = journal.dropped_at(50, 50, &head(1), again).await?;
    assert_eq!(first, Some(0));
    let mut m = ask(91, "ask-91", 50, "a");
    m.env.about.as_mut().unwrap().head = Some(head(1));
    journal.enqueue(&m, intake()).await?;
    // An ask for 51 is before it.
    let a = journal.queue().asks().iter().find(|a| a.pr == 50).unwrap();
    let item = json!({"repo":a.repo,"pr":a.pr,"head":a.head,"id":a.request,"at":a.revision});
    let dropped = journal
        .drop_ask("again", &item, &at(again, 3), &|| Ok(()))
        .await?;
    assert!(dropped.is_some());
    // The next write moves it over the old one.
    journal
        .enqueue(&ask(92, "ask-92", 52, "a"), intake())
        .await?;
    let first = journal.dropped_at(50, 50, &head(1), again).await?;
    assert_eq!(first, Some(3));
    Ok(())
}

/// The bucket was made again, and the lease of another holder has the same revision.
#[tokio::test]
async fn a_drop_writes_over_no_other_lease_at_its_revision() -> anyhow::Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let h = std::sync::Arc::new(hub.connect("lander"));
    let ttl = chrono::Duration::seconds(60);
    let mut journal = Journal::acquire(h.clone(), "hgl-ai", "first", ttl).await?;
    journal.enqueue(&ask(1, "ask-1", 50, "a"), intake()).await?;
    let item = front(&journal);
    let evt = h.stream_state("evt.>").await?;
    let revision = journal.revision();
    hub.remake_stream("KV_doc_lander");
    let filler = "doc.lander.filler";
    let mut at = h.doc_create(filler, json!({})).await?;
    while at.0 + 1 < revision.0 {
        at = h.doc_update(filler, json!({}), at).await?;
    }
    let other = Journal::acquire(h.clone(), "hgl-ai", "other", ttl).await?;
    let before = h.doc_get(DISPATCH).await?.unwrap();
    assert_eq!(before.revision, revision);
    let dropped = journal.drop_ask("drop-1", &item, &evt, &|| Ok(())).await;
    assert!(dropped.unwrap_err().is::<hgl_ai_kit::LeaseError>());
    assert_eq!(h.doc_get(DISPATCH).await?.unwrap(), before);
    assert!(other.release().await?);
    Ok(())
}

/// hgl-ai#5258: the row of a `set-aside` or its document has lost what was answered. The one
/// that has it gives the answer, before the row moves and after, and no save is held up. Where
/// neither has it, the override waits. A document for another ask is no version of the row:
/// it holds up the save, and the override waits.
#[tokio::test]
async fn a_set_aside_keeps_its_answer_in_the_document_that_it_moves_to() -> anyhow::Result<()> {
    let aside = |outcome: Value| json!({"attempt":"nonce-1","state":"Landed","outcome":outcome});
    let whole = Some(aside(json!("missed")));
    let undone = Some(aside(Value::Null));
    let none = None;
    let same = ("", Value::Null);
    let damaged = ("revision", json!("text"));
    let another = ("pr", json!(36));
    for (row, saved, (part, new), answers) in [
        (&whole, &none, &same, true),
        (&whole, &undone, &same, true),
        (&none, &whole, &same, true),
        (&undone, &whole, &same, true),
        (&none, &whole, &damaged, true),
        (&none, &undone, &same, false),
        (&none, &undone, &damaged, false),
        (&undone, &none, &same, false),
        (&whole, &none, &another, false),
        (&whole, &undone, &another, false),
        (&none, &whole, &another, false),
    ] {
        let case = format!("{row:?} {saved:?} {part}");
        let mut old = Queue::new("hgl-ai")?;
        old.apply(&ask(1, "ask-1", 1, "a"), intake())?;
        let entry = old.asks()[0].clone();
        old.refuse(&entry)?;
        let drop = |aside: &Option<Value>| {
            let mut drop = json!({"by":"aside","ask":entry});
            if let Some(aside) = aside {
                drop["aside"] = aside.clone();
            }
            drop
        };
        let mut value = json!(old);
        value["attempt"] = Value::Null;
        value["drops"] = json!([drop(row)]);
        let (hub, _) = MemoryHub::scripted();
        let h = std::sync::Arc::new(hub.connect("lander"));
        h.doc_create(DISPATCH, value).await?;
        let name = "doc.lander.dropped.hgl-ai.aside";
        let mut archived = drop(saved);
        if !part.is_empty() {
            archived["ask"][*part] = new.clone();
        }
        h.doc_create(name, archived.clone()).await?;
        let ttl = chrono::Duration::seconds(60);
        let mut journal = Journal::acquire(h.clone(), "hgl-ai", "first", ttl).await?;
        let check = async || -> anyhow::Result<()> {
            let read = Journal::dropped(h.as_ref(), "hgl-ai", "aside").await;
            if answers {
                assert_eq!(
                    read?,
                    Some((entry.clone(), whole.clone().unwrap())),
                    "{case}"
                );
            } else {
                let e = read.unwrap_err();
                assert!(
                    e.is::<hgl_ai_lander::journal::UnreadDrop>(),
                    "{case}: {e:#}"
                );
            }
            Ok(())
        };
        check().await?;
        let saves = journal.enqueue(&ask(2, "ask-2", 2, "a"), intake()).await;
        let left = h.doc_get(DISPATCH).await?.unwrap().value;
        let now = h.doc_get(name).await?.unwrap().value;
        if *part == "pr" {
            let e = saves.unwrap_err();
            assert!(e.is::<hgl_ai_lander::queue::NotNow>(), "{case}: {e:#}");
            assert_eq!(left["drops"], json!([drop(row)]), "{case}");
            assert_eq!(now, archived, "{case}");
        } else {
            saves?;
            assert!(left["drops"].as_array().is_none_or(Vec::is_empty), "{left}");
            let best = if answers { &whole } else { &undone };
            assert_eq!(now, drop(best), "{case}");
        }
        check().await?;
    }
    Ok(())
}

/// hgl-ai#5258: a value that was kept beside the document has the answer that this has lost. One
/// that does not read counts only where no other has it, in whatever order they are read.
#[tokio::test]
async fn a_kept_answer_counts_beside_a_kept_value_that_does_not_read() -> anyhow::Result<()> {
    use sha2::{Digest, Sha256};
    let mut old = Queue::new("hgl-ai")?;
    old.apply(&ask(1, "ask-1", 1, "a"), intake())?;
    let entry = old.asks()[0].clone();
    old.refuse(&entry)?;
    let mut dispatch = json!(old);
    dispatch["attempt"] = Value::Null;
    let plain = json!({"by":"aside","ask":entry});
    let aside = json!({"attempt":"nonce-1","state":"Dispatched","outcome":"missed"});
    let mut whole = plain.clone();
    whole["aside"] = aside.clone();
    let digest = format!("{:x}", Sha256::digest(whole.to_string()));
    let first = format!("doc.lander.unread.dropped.hgl-ai.aside.{}", &digest[..16]);
    let spare = format!("{first}.1");
    for (bad, good) in [
        (&first, Some(&spare)),
        (&spare, Some(&first)),
        (&first, None),
    ] {
        let (hub, _) = MemoryHub::scripted();
        let h = hub.connect("lander");
        h.doc_create(DISPATCH, dispatch.clone()).await?;
        let name = "doc.lander.dropped.hgl-ai.aside";
        h.doc_create(name, plain.clone()).await?;
        h.doc_create(bad, json!(7)).await?;
        if let Some(good) = good {
            h.doc_create(good, whole.clone()).await?;
        }
        let read = Journal::dropped(&h, "hgl-ai", "aside").await;
        if good.is_some() {
            assert_eq!(read?, Some((entry.clone(), aside.clone())), "{bad}");
        } else {
            let e = read.unwrap_err();
            assert!(e.is::<hgl_ai_lander::journal::UnreadDrop>(), "{e:#}");
        }
    }
    Ok(())
}

/// hgl-ai#5258: one record has a part of the answer with the attempt, one a part without it, and
/// a kept value the whole answer of another attempt. The override waits, before the row moves
/// and after.
#[tokio::test]
async fn a_record_that_says_less_hides_no_conflict_of_two_attempts() -> anyhow::Result<()> {
    use sha2::{Digest, Sha256};
    let named = json!({"attempt":"nonce-2","state":"Dispatched"});
    let unnamed = json!({"state":"Dispatched"});
    let whole = json!({"attempt":"nonce-1","state":"Dispatched","outcome":"missed"});
    for (row, saved) in [(&named, &unnamed), (&unnamed, &named)] {
        let mut old = Queue::new("hgl-ai")?;
        old.apply(&ask(1, "ask-1", 1, "a"), intake())?;
        let entry = old.asks()[0].clone();
        old.refuse(&entry)?;
        let drop = |aside: &Value| json!({"by":"aside","ask":entry,"aside":aside});
        let mut value = json!(old);
        value["attempt"] = Value::Null;
        value["drops"] = json!([drop(row)]);
        let (hub, _) = MemoryHub::scripted();
        let h = std::sync::Arc::new(hub.connect("lander"));
        h.doc_create(DISPATCH, value).await?;
        let name = "doc.lander.dropped.hgl-ai.aside";
        h.doc_create(name, drop(saved)).await?;
        let kept = drop(&whole);
        let digest = format!("{:x}", Sha256::digest(kept.to_string()));
        let copy = format!("doc.lander.unread.dropped.hgl-ai.aside.{}", &digest[..16]);
        h.doc_create(&copy, kept).await?;
        let waits = async || {
            let read = Journal::dropped(h.as_ref(), "hgl-ai", "aside").await;
            let e = read.unwrap_err();
            assert!(e.is::<hgl_ai_lander::journal::UnreadDrop>(), "{row}: {e:#}");
        };
        waits().await;
        let ttl = chrono::Duration::seconds(60);
        let mut journal = Journal::acquire(h.clone(), "hgl-ai", "first", ttl).await?;
        journal.enqueue(&ask(2, "ask-2", 2, "a"), intake()).await?;
        let left = h.doc_get(DISPATCH).await?.unwrap().value;
        assert!(left["drops"].as_array().is_none_or(Vec::is_empty), "{left}");
        waits().await;
    }
    Ok(())
}

/// hgl-ai#5255: a document beside the queue that does not read holds up no save. Its old
/// value is kept.
#[tokio::test]
async fn unreadable_documents_beside_the_queue_are_rebuilt() -> anyhow::Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let h = std::sync::Arc::new(hub.connect("lander"));
    let ttl = chrono::Duration::seconds(60);
    let mut journal = Journal::acquire(h.clone(), "hgl-ai", "first", ttl).await?;
    let old = ask(1, "ask-1", 50, "a");
    journal.enqueue(&old, intake()).await?;
    let (item, a) = (front(&journal), journal.queue().asks()[0].clone());
    let evt = h.stream_state("evt.>").await?;
    let dropped = journal.drop_ask("drop-1", &item, &evt, &|| Ok(())).await?;
    assert!(dropped.is_some());
    let fence = format!("doc.lander.fence.hgl-ai.50.{}.{}", a.task(), a.head);
    let newest = "doc.lander.newest.hgl-ai.50";
    let bad = json!({"seq":"text"});
    for name in [
        "doc.lander.spent.hgl-ai.ask-1",
        "doc.lander.place.hgl-ai.1",
        "doc.lander.dropped.hgl-ai.drop-1",
        newest,
        fence.as_str(),
    ] {
        h.doc_create(name, bad.clone()).await?;
    }
    // The next save moves all of these out of the dispatch document.
    journal.enqueue(&ask(2, "ask-2", 51, "a"), intake()).await?;
    assert_eq!(journal.taken(&old).await?.as_deref(), Some("ask-1"));
    let read = Journal::dropped(h.as_ref(), "hgl-ai", "drop-1").await?;
    assert_eq!(read, Some((a.clone(), Value::Null)));
    let place = h.doc_get("doc.lander.place.hgl-ai.1").await?.unwrap();
    assert_eq!(place.value, json!({"request":"ask-1"}));
    let at = async |journal: &Journal| {
        let found = journal.dropped_at(50, a.task(), &a.head, evt.created);
        found.await
    };
    assert_eq!(at(&journal).await?, Some(evt.last));
    let kept = h.doc_keys("doc.lander.unread.").await?;
    assert_eq!(kept.len(), 5, "{kept:?}");
    for name in &kept {
        assert_eq!(h.doc_get(name).await?.unwrap().value, bad);
    }
    // They can also be met by an ask first. A lost fence still refuses: the head counts as
    // dropped now.
    for name in [newest, fence.as_str()] {
        let doc = h.doc_get(name).await?.unwrap();
        h.doc_update(name, bad.clone(), doc.revision).await?;
    }
    let told = hub.connect("forge");
    let event = hgl_ai_kit::Draft::new("evt.forge.comment", json!({}));
    let last = told.publish(event).await?.place.seq;
    assert_eq!(at(&journal).await?, Some(last));
    assert_eq!(at(&journal).await?, Some(last));
    journal.enqueue(&ask(3, "ask-3", 50, "b"), intake()).await?;
    assert_eq!(journal.queue().asks().len(), 2);
    Ok(())
}

/// The save reached the hub, and its answer was lost. The lease that is still in force there
/// goes all the same, so that the next holder does not wait for its end.
#[tokio::test]
async fn a_lease_goes_though_the_answer_of_its_last_save_was_lost() -> anyhow::Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let h = std::sync::Arc::new(hub.connect("lander"));
    let ttl = chrono::Duration::seconds(60);
    let mut journal = Journal::acquire(h.clone(), "hgl-ai", "first", ttl).await?;
    let new = ask(1, "ask-1", 50, "a");
    let written = hub.gate(&format!("wrote:{DISPATCH}"));
    tokio::select! {
        saved = journal.enqueue(&new, intake()) => panic!("{saved:?}"),
        () = written.reached() => {}
    }
    assert!(journal.release().await?);
    let next = Journal::acquire(h.clone(), "hgl-ai", "next", ttl).await?;
    assert_eq!(next.taken(&new).await?.as_deref(), Some("ask-1"));
    Ok(())
}

/// hgl-ai#5255: an edited document can have two fences of one head, or one that is over. The
/// newest one counts, in the dispatch document and in the fence's own.
#[tokio::test]
async fn the_newest_of_doubled_fences_counts() -> anyhow::Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let h = std::sync::Arc::new(hub.connect("lander"));
    let ttl = chrono::Duration::seconds(60);
    let made = h.stream_state("evt.>").await?.created;
    let head = |n: u64| format!("{n:040x}");
    let row = |n, after, ended| json!({"pr":50,"task":50,"head":head(n),"after":after,"made":made,"ended":ended});
    let mut journal = Journal::acquire(h.clone(), "hgl-ai", "next", ttl).await?;
    journal.enqueue(&ask(1, "ask-1", 51, "a"), intake()).await?;
    assert!(journal.release().await?);
    let doc = h.doc_get(DISPATCH).await?.unwrap();
    let mut value = doc.value;
    let mut rows = vec![
        row(1, 3, false),
        row(1, 7, false),
        row(2, 7, true),
        row(2, 3, false),
        row(3, 5, false),
        row(3, 5, true),
        row(4, 7, false),
        row(5, 7, true),
    ];
    // One save moves 32 rows, so the older ones of the last two heads stay for the next.
    rows.extend((100..124).map(|n| row(n, 1, false)));
    rows.extend([row(4, 3, true), row(5, 3, false)]);
    value["fences"] = json!(rows);
    h.doc_update(DISPATCH, value, doc.revision).await?;
    let mut journal = Journal::acquire(h.clone(), "hgl-ai", "last", ttl).await?;
    for (seq, inline) in [(2, 34), (3, 2), (4, 0)] {
        let saved = h.doc_get(DISPATCH).await?.unwrap().value;
        let left = saved
            .get("fences")
            .map_or(0, |f| f.as_array().unwrap().len());
        assert_eq!(left, inline);
        for (n, after) in [(1, Some(7)), (2, None), (3, None), (4, Some(7)), (5, None)] {
            let known = journal.dropped_at(50, 50, &head(n), made).await?;
            assert_eq!(known, after, "{inline} {n}");
        }
        let more = ask(seq, &format!("ask-{seq}"), 50 + seq, "a");
        journal.enqueue(&more, intake()).await?;
    }
    Ok(())
}

/// A member of a saved train gate.
fn member(pr: u64, main: &str, tip: &str) -> Value {
    json!({
        "request": format!("land-{pr}"), "visit": "first", "after": 1, "overlaps": [],
        "staged": {"pr": pr, "main": main.repeat(40), "merge": tip.repeat(40),
                   "head": "d".repeat(40), "tree": "e".repeat(40)}
    })
}

#[tokio::test]
async fn status_matches_the_saved_gates_in_landing_order() -> anyhow::Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let h = hub.connect("lander");
    let mut alpha = json!({
        "train_gate": {"members": [member(42, "a", "b"), member(17, "b", "c")],
                       "platforms": ["linux-x86_64"]},
        "train_refusals": 2
    });
    let beta = json!({
        "train_gate": {"members": [member(31, "a", "b")], "platforms": ["linux-x86_64"]}
    });
    h.doc_create("doc.lander.dispatch.gamma", json!({"gates": [{}]}))
        .await?;
    h.doc_create("doc.lander.dispatch.beta", beta).await?;
    let key = "doc.lander.dispatch.alpha";
    let rev = h.doc_create(key, alpha.clone()).await?;
    for example in [
        include_str!(
            "../../../contracts/lander/cmd.lander.status.v1.examples/ok/gates-by-repository.json"
        ),
        include_str!(
            "../../../contracts/lander/cmd.lander.status.v1.examples/ok/one-repository.json"
        ),
        include_str!(
            "../../../contracts/lander/cmd.lander.status.v1.examples/ok/no-running-gate.json"
        ),
    ] {
        let run: Value = serde_json::from_str(example)?;
        let rows = Journal::train_status(&h, run["args"][1].as_str()).await?;
        assert_eq!(json!(rows), run["result"]);
    }
    alpha["train_gate"]["members"][1]["staged"]["pr"] = json!(42);
    h.doc_update(key, alpha, rev).await?;
    assert!(Journal::train_status(&h, Some("alpha")).await.is_err());
    Ok(())
}

/// hgl-ai#8292: the JSON says why a train is held, as the text does, and has no `held` once the
/// train goes on.
#[tokio::test]
async fn status_says_why_a_train_is_held_until_it_goes_on() -> anyhow::Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let h = hub.connect("lander");
    let members = [
        member(34, "a", "b"),
        member(36, "b", "c"),
        member(41, "c", "f"),
    ];
    let goes_on = json!({"train_gate": {"members": members, "platforms": ["linux-x86_64"]}});
    let command = "hgl-ai rules set lander.figures.red_builds 63 --reason TEXT";
    let mut held = goes_on.clone();
    held["train_held"] = json!({"spent": 20, "next": 43, "figure": 24, "command": command});
    let key = "doc.lander.dispatch.demo";
    let rev = h.doc_create(key, held).await?;
    let run: Value = serde_json::from_str(include_str!(
        "../../../contracts/lander/cmd.lander.status.v1.examples/ok/train-held-without-since.json"
    ))?;
    let rows = Journal::train_status(&h, Some("demo")).await?;
    assert_eq!(json!(rows), run["result"]);
    let text = rows[0].to_string();
    assert!(text.ends_with(&format!("To go on: {command}")), "{text}");
    // One that cannot be read is no train that goes on (hgl-ai#8480).
    let mut damaged = goes_on.clone();
    damaged["train_held"] = json!(1);
    let rev = h.doc_update(key, damaged, rev).await?;
    let unread = Journal::train_status(&h, Some("demo")).await.unwrap_err();
    assert!(format!("{unread:#}").contains("train_held"), "{unread:#}");
    h.doc_update(key, goes_on, rev).await?;
    let run: Value = serde_json::from_str(include_str!(
        "../../../contracts/lander/cmd.lander.status.v1.examples/ok/train-goes-on.json"
    ))?;
    let rows = Journal::train_status(&h, Some("demo")).await?;
    assert_eq!(json!(rows), run["result"]);
    let text = rows[0].to_string();
    assert!(!text.contains("waits for a person"), "{text}");
    Ok(())
}
