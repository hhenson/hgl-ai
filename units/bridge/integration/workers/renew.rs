//! `seat-renew`: the operator's way past a seat's document that cannot be read
//! (hgl-ai#4397), from each fault to the seat's next turn.
use super::*;

const WORKER: &str = "worker.impl.demo.12";

fn renewal(seat: &str, at: kit::Revision) -> Value {
    let item = json!({"id":seat,"at":at.0,"host":PLAYED_HOST});
    ways::override_of("seat-renew", item)
}

/// The rewrite of the request `r1`, as the document says it.
fn lost(at: kit::Revision, turns_whole: bool, parts: &[&str]) -> Value {
    json!([{"request":"r1","revision":at.0,"turns_whole":turns_whole,"lost":parts}])
}

/// The worker's document goes bad by `change`. The document and its revision.
async fn spoil(w: &W, change: impl FnOnce(&mut Value)) -> (Value, kit::Revision) {
    w.amend(PLAYED_HOST, DOC, change).await;
    let doc = writer(&w.h).doc_get(DOC).await.unwrap().unwrap();
    (doc.value, doc.revision)
}

/// A bound worker whose first turn is over.
async fn worked(w: &W) {
    w.bind("impl", 1).await;
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    w.until(DOC, |d| d["turns"][0]["published"] == true).await;
}

#[tokio::test(start_paused = true)]
async fn a_worker_with_one_bad_ask_works_on_under_its_binding() {
    let mut w = W::new().await;
    let running = w.start().await;
    worked(&w).await;
    let (raw, bad) = spoil(&w, |d| d["asks"] = malformed()).await;
    w.beats(1).await;
    assert_held(&held(&w.h).await, WORKER, bad);
    let record = ways::done(&w.h, "r1", renewal(WORKER, bad)).await;
    assert_eq!(record["before"], raw);
    assert_eq!(record["set_aside"], json!(["dropped: asks[0]"]));
    let doc = w.h.doc(DOC).await;
    assert_eq!(doc["renewed"], lost(bad, true, &["asks[0]"]));
    for kept in ["bindings", "turns"] {
        assert_eq!(doc[kept], raw[kept], "{kept}");
    }
    assert!(doc.get("voided").is_none());
    w.roles.answers(wrote(H2));
    let second = w.assign("second").await;
    w.beats(1).await;
    w.h.ack(&second).await;
    assert_none_held(&held(&w.h).await);
    // Asked again it is answered from its record.
    ways::done(&w.h, "r1", renewal(WORKER, bad)).await;
    running.stop().await.unwrap();
    check_but(&mut w.h, DOC, bad);
    w.check_turns();
}

/// The number of the bad row is not in the document, and the coordinator's decision has it.
#[tokio::test(start_paused = true)]
async fn the_bind_after_a_bad_binding_has_a_number_that_none_had() {
    let mut w = W::new().await;
    let running = w.start().await;
    worked(&w).await;
    let file = "coordinator/evt.coordinator.decision.v2.examples/ok/v3-assign-binds-a-worker.json";
    let text = std::fs::read(contracts().join(file)).unwrap();
    let mut decision = serde_json::from_slice::<Value>(&text).unwrap()["body"].clone();
    decision["binding"]["worker"] = json!(worker("impl"));
    decision["binding"]["number"] = json!(2);
    let decided = Draft::new("evt.coordinator.decision", decision).v(2);
    let coordinator = w.h.p.connect("coordinator");
    coordinator.publish(decided.about(demo())).await.unwrap();
    let row = json!({"number":"2","host":PLAYED_HOST});
    let (_, bad) = spoil(&w, |d| d["bindings"].as_array_mut().unwrap().push(row)).await;
    let record = ways::done(&w.h, "r1", renewal(WORKER, bad)).await;
    let said = record["set_aside"].to_string();
    assert!(said.contains("binds the worker again"), "{said}");
    let doc = w.h.doc(DOC).await;
    assert_eq!(doc["renewed"], lost(bad, true, &["bindings[1]"]));
    assert_eq!(doc["bindings"].as_array().unwrap().len(), 1);
    assert_eq!(doc["bindings"][0]["void"], true);
    assert_eq!(doc["voided"], json!([2]));
    let reply = w.ask(here("impl", 2)).await;
    assert_eq!(reply["state"], "refused", "{reply}");
    w.bind("impl", 3).await;
    w.roles.answers(wrote(H2));
    let second = w.assign("second").await;
    w.beats(1).await;
    w.h.ack(&second).await;
    running.stop().await.unwrap();
    check_but(&mut w.h, DOC, bad);
}

/// The bridge stopped under a writer's turn, whose record then cannot be read.
#[tokio::test(start_paused = true)]
async fn a_bad_turn_that_ran_gets_its_end_from_its_published_start() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    let cut = w.cut_waiting(running).await;
    let (_, bad) = spoil(&w, |d| {
        d["asks"] = json!([]);
        d["turn"]["started_at"] = json!(5);
    })
    .await;
    // The round end that the turn owes, which runs alone.
    w.roles.answers(alone(H1));
    let running = w.start().await;
    ways::done(&w.h, "r1", renewal(WORKER, bad)).await;
    let doc = w.until(DOC, |d| d["turns"][0]["published"] == true).await;
    assert_eq!(doc["renewed"], lost(bad, true, &["turn"]));
    assert!(doc["bindings"][0].get("void").is_none());
    let end = &doc["turns"][0];
    assert_eq!(
        (&end["id"], &end["body"]["id"]),
        (&cut["end_id"], &cut["id"])
    );
    assert_eq!(end["body"]["phase"], "failed");
    assert_eq!(end["body"]["ending"], json!({"kind":"restart"}));
    assert_eq!(end["owed"]["host"], PLAYED_HOST);
    let mut stated = w.turns("failed");
    stated.retain(|end| end.body["id"] == cut["id"]);
    assert_eq!(stated.len(), 1);
    assert_eq!(cut["end_id"], stated[0].env.id);
    running.stop().await.unwrap();
    check_but(&mut w.h, DOC, bad);
}

#[tokio::test(start_paused = true)]
async fn a_bad_end_is_dropped_and_said_to_leave_work_in_its_tree() {
    let mut w = W::new().await;
    let running = w.start().await;
    worked(&w).await;
    let (raw, bad) = spoil(&w, |d| d["turns"][0]["model_ran"] = json!("bad")).await;
    let record = ways::done(&w.h, "r1", renewal(WORKER, bad)).await;
    let tree = format!("the tree of demo#12 may hold work that was not pushed, on: {PLAYED_HOST}");
    assert_eq!(record["set_aside"], json!([tree, "dropped: turns[0]"]));
    let doc = w.h.doc(DOC).await;
    assert_eq!(doc["renewed"], lost(bad, false, &["turns[0]"]));
    assert_eq!(doc["bindings"], raw["bindings"]);
    w.roles.answers(wrote(H2));
    let second = w.assign("second").await;
    w.beats(1).await;
    w.h.ack(&second).await;
    running.stop().await.unwrap();
    check_but(&mut w.h, DOC, bad);
}

#[tokio::test(start_paused = true)]
async fn a_control_seat_lists_its_open_topics_again() {
    let mut h = H::new(json!([])).await;
    let hub = writer(&h);
    let topic = |issue: u64| json!({"kind":"topic","name":"desk","repo":"demo","issue":issue});
    for (issue, cleared) in [(12, false), (13, true)] {
        let mut doc = json!({"seat":topic(issue),"repo":"demo","issue":issue,"bindings":[]});
        if cleared {
            doc["cleared"] = json!(true);
        }
        let key = format!("doc.bridge.seat.topic.desk.demo.{issue}");
        hub.doc_create(&key, doc).await.unwrap();
    }
    let raw = json!({"seat":desk(),"serving":PLAYED_HOST,"asks":malformed(),
        "topics":[{"kind":"topic","name":"other","repo":"demo","issue":12},topic(13),
            topic(14)]});
    let at = hub.doc_create(SEAT, raw.clone()).await.unwrap();
    let running = h.start().await;
    assert_held(&held(&h).await, "control.desk", at);
    let record = ways::done(&h, "r1", renewal("control.desk", at)).await;
    assert_eq!(record["before"], raw);
    let doc = h.record().await;
    assert_eq!(doc["topics"], json!([topic(12)]));
    assert_eq!(doc["serving"], PLAYED_HOST);
    assert_eq!(
        doc["renewed"],
        lost(
            at,
            true,
            &["asks[0]", "topics[0]", "topics[1]", "topics[2]"]
        )
    );
    let waits = h.send("waits").await;
    h.p.clock.advance(chrono::Duration::seconds(31));
    h.ack(&waits).await;
    assert_none_held(&held(&h).await);
    running.stop().await.unwrap();
    check_but(&mut h, SEAT, at);
}

/// The lease of another host's bridge, which cannot be asked whether it still serves.
#[tokio::test(start_paused = true)]
async fn a_control_seat_of_another_host_is_renewed_only_after_its_lease() {
    let _tree = scope::shared(&contracts(), false);
    for (age, over) in [(0, false), (121, true)] {
        let mut h = H::new(json!([])).await;
        let hub = writer(&h);
        let raw = json!({"seat":desk(),"serving":"second","asks":malformed()});
        let at = hub.doc_create(SEAT, raw).await.unwrap();
        h.p.clock.advance(chrono::Duration::seconds(age));
        let running = h.start().await;
        let body = renewal("control.desk", at);
        if over {
            ways::done(&h, "r1", body).await;
        } else {
            let why = ways::refused(&h, "r1", body).await;
            assert!(why.contains("another host may still serve"), "{why}");
            let live = hub.doc_get(SEAT).await.unwrap().unwrap();
            assert_eq!(live.revision, at);
        }
        running.stop().await.unwrap();
        check_but(&mut h, SEAT, at);
    }
}

/// The bridge ended after it kept the raw document, and then again after the rewrite.
#[tokio::test(start_paused = true)]
async fn a_request_that_a_crash_cut_short_is_done_once() {
    let mut w = W::new().await;
    let hub = writer(&w.h);
    let raw = json!({"seat":worker("impl"),"repo":"demo","issue":12,"asks":malformed(),
        "bindings":[{"number":1,"host":PLAYED_HOST,"account":"login","model":"model-a",
            "step":"dec-impl-1","request":"r"}]});
    let at = hub.doc_create(DOC, raw.clone()).await.unwrap();
    hub.doc_create("doc.bridge.before.r1", raw.clone())
        .await
        .unwrap();
    let running = w.start().await;
    let record = ways::done(&w.h, "r1", renewal(WORKER, at)).await;
    assert_eq!(record["before"], raw);
    let doc = w.h.doc(DOC).await;
    assert_eq!(doc["renewed"], lost(at, true, &["asks[0]"]));

    // The document has the rewrite of `r2`, and the hub no record of that.
    hub.doc_create("doc.bridge.before.r2", raw.clone())
        .await
        .unwrap();
    let row = json!({"request":"r2","revision":at.0,"turns_whole":true,"lost":["handoff"]});
    w.amend(PLAYED_HOST, DOC, |d| {
        d["renewed"].as_array_mut().unwrap().push(row);
    })
    .await;
    let record = ways::done(&w.h, "r2", renewal(WORKER, at)).await;
    assert_eq!(record["before"], raw);
    assert_eq!(record["set_aside"], json!(["dropped: handoff"]));
    let rows = w.h.doc(DOC).await["renewed"].clone();
    assert_eq!(rows.as_array().unwrap().len(), 2);
    running.stop().await.unwrap();
    check_but(&mut w.h, DOC, at);
}

#[tokio::test(start_paused = true)]
async fn nothing_is_renewed_that_is_not_as_the_operator_says() {
    let w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    let good = writer(&w.h).doc_get(DOC).await.unwrap().unwrap().revision;
    let why = ways::refused(&w.h, "r1", renewal(WORKER, good)).await;
    assert!(why.contains("can read"), "{why}");
    let why = ways::refused(&w.h, "r2", renewal("worker.test.demo.12", good)).await;
    assert!(why.contains("there is no"), "{why}");
    let (_, bad) = spoil(&w, |d| d["asks"] = malformed()).await;
    let why = ways::refused(&w.h, "r3", renewal(WORKER, good)).await;
    assert!(why.contains(&format!("--at {}", bad.0)), "{why}");
    let mut other = renewal(WORKER, bad);
    other["item"]["host"] = json!("second");
    let why = ways::refused(&w.h, "r4", other).await;
    assert!(why.contains("the request names second"), "{why}");
    let live = writer(&w.h).doc_get(DOC).await.unwrap().unwrap();
    assert_eq!(live.revision, bad);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_seat_whose_turn_runs_here_is_not_renewed() {
    let w = W::new().await;
    w.roles.hold(1);
    w.roles.pipes_reply(1);
    let running = w.start().await;
    w.bind("impl", 1).await;
    w.assign("long").await;
    let reply = w.roles.replied(&w.h.p.hub, 1).await;
    assert!(reply["accepted"].is_object(), "{reply}");
    let (_, bad) = spoil(&w, |d| d["asks"] = malformed()).await;
    w.beats(1).await;
    let why = ways::refused(&w.h, "r1", renewal(WORKER, bad)).await;
    assert!(why.contains("runs here"), "{why}");
    running.stop().await.unwrap();
}
