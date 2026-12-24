//! A seat's document that cannot be read holds that seat alone (hgl-ai#4393).
use super::*;
use hgl_ai_kit::Hub;
use std::sync::Arc;

fn desk() -> Value {
    json!({"kind":"control","name":"desk"})
}

/// An ask with no kind, which the contract refuses.
fn malformed() -> Value {
    json!([{"id":"q-0123abcd"}])
}

/// The bridge's own user of the hub, as a writer of its documents.
fn writer(h: &H) -> Arc<dyn Hub> {
    h.p.connect(&h.p.identity("bridge"))
}

/// What health says of the seats' documents.
async fn held(h: &H) -> String {
    let hub = h.p.connect("operator");
    let until = h.p.clock.now() + chrono::Duration::hours(1);
    let draft = Draft::new("req.bridge.health", json!({}));
    let Answer::Reply(m) = hub.request(draft, until).await.unwrap() else {
        panic!("no answer")
    };
    let checks = m.body["value"]["checks"].as_array().unwrap();
    let row = checks.iter().find(|c| c["name"] == "seat-documents");
    row.unwrap().to_string()
}

fn assert_held(row: &str, seat: &str, at: kit::Revision) {
    let document = format!("doc.bridge.seat.{seat} at revision {} cannot be read", at.0);
    let way = format!(
        "hgl-ai bridge override seat renew {seat} --at {} --host {PLAYED_HOST} --reason TEXT",
        at.0
    );
    assert!(row.contains(&document) && row.contains(&way), "{row}");
}

fn assert_none_held(row: &str) {
    assert!(row.contains("none holds its seat"), "{row}");
}

/// The document that the test wrote at `at` is the only thing that its contract
/// refuses: the bridge has written nothing like it.
fn check_but(h: &mut H, document: &str, at: kit::Revision) {
    let found = h.p.check_published(&unit());
    let own = format!("{document} at {}: doc.bridge.seat.v2: ", at.0);
    assert!(
        matches!(found.as_slice(), [one] if one.starts_with(&own)),
        "{found:#?}"
    );
}

async fn send_other(h: &H, id: &str) -> Place {
    let note = Draft::new("note.assign", json!({"text":"private"})).id(id);
    let hub = h.p.connect("coordinator");
    hub.send_note("other", note).await.unwrap().place
}

/// The rules with a second control seat, `other`, on this host.
fn with_other(holds: Value) -> Value {
    let mut rules = rules(holds);
    let mut other = rules["seat"][0].clone();
    other["name"] = json!("other");
    rules["seat"].as_array_mut().unwrap().push(other);
    rules
}

#[tokio::test(start_paused = true)]
async fn a_control_seat_is_held_alone_until_its_document_can_be_read() {
    let mut h = H::new(json!([])).await;
    h.change(with_other(json!([]))).await;
    let hub = writer(&h);
    let mut doc = json!({"seat":desk(),"serving":PLAYED_HOST,"asks":malformed()});
    let at = hub.doc_create(SEAT, doc.clone()).await.unwrap();
    let running = h.start().await;
    let waits = h.send("waits").await;
    let goes = send_other(&h, "goes").await;
    h.ack(&goes).await;
    assert_eq!(h.roles.runs().len(), 1);
    assert_held(&held(&h).await, "control.desk", at);
    assert!(h.p.hub.events(&waits).is_empty());
    // Nobody wrote it: it is still at the revision of the test's own write.
    doc["asks"] = json!([]);
    hub.doc_update(SEAT, doc, at).await.unwrap();
    h.p.clock.advance(chrono::Duration::seconds(31));
    h.ack(&waits).await;
    assert_eq!(h.roles.runs().len(), 2);
    assert_none_held(&held(&h).await);
    running.stop().await.unwrap();
    check_but(&mut h, SEAT, at);
}

/// The rules have the seat here no more, and its last lease is this host's. The
/// host can still be stopped for a restart.
#[tokio::test(start_paused = true)]
async fn a_retired_seat_is_held_alone_and_keeps_no_host_from_its_restart() {
    let mut h = H::new(json!([])).await;
    let only_other = |holds: Value| {
        let mut rules = with_other(holds);
        rules["seat"].as_array_mut().unwrap().remove(0);
        rules
    };
    h.change(only_other(json!([]))).await;
    let hub = writer(&h);
    let doc = json!({"seat":desk(),"serving":PLAYED_HOST,"asks":malformed()});
    let at = hub.doc_create(SEAT, doc).await.unwrap();
    let running = h.start().await;
    let goes = send_other(&h, "goes").await;
    h.ack(&goes).await;
    assert_held(&held(&h).await, "control.desk", at);
    h.change(only_other(json!([restart()]))).await;
    h.p.hub
        .until(|hub| !messages(hub, "evt.bridge.drain").is_empty())
        .await;
    assert_eq!(h.events("evt.bridge.drain")[0].body["outcome"], "stopped");
    let live = hub.doc_get(SEAT).await.unwrap().unwrap();
    assert_eq!(live.revision, at);
    running.stop().await.unwrap();
    check_but(&mut h, SEAT, at);
}

#[tokio::test(start_paused = true)]
async fn a_topic_is_held_and_its_control_seat_goes_on() {
    let mut h = H::new(json!([])).await;
    let hub = writer(&h);
    let to = json!({"kind":"topic","name":"desk","repo":"demo","issue":12});
    let own = json!({"seat":desk(),"asks":[],"topics":[to]});
    hub.doc_create(SEAT, own).await.unwrap();
    let mut doc = json!({"seat":to,"repo":"demo","issue":12,"bindings":[],"turns":[],
        "asks":malformed()});
    let at = hub.doc_create(TOPIC, doc.clone()).await.unwrap();
    let running = h.start().await;
    let waits = h.send_task("waits").await;
    let goes = h.send("goes").await;
    h.ack(&goes).await;
    assert_eq!(h.roles.runs().len(), 1);
    assert_held(&held(&h).await, "topic.desk.demo.12", at);
    // The end of a wait is refused with the reason, and writes nothing.
    let body = json!({"wait":{"seat":to,"task":{"repo":"demo","issue":12},
        "ask":"q-0123abcd"},"decision":{"action":"end"},"reason":"cancel"});
    let id = h.p.ask("bridge", "run", body).unwrap();
    h.p.hub.until(|_| h.p.reply(&id).is_some()).await;
    let reply = h.p.reply(&id).unwrap().body;
    assert_eq!(reply["state"], "refused", "{reply}");
    assert!(reply.to_string().contains("cannot be read"), "{reply}");
    let live = hub.doc_get(TOPIC).await.unwrap().unwrap();
    assert_eq!(live.revision, at);
    doc["asks"] = json!([]);
    hub.doc_update(TOPIC, doc, at).await.unwrap();
    h.p.clock.advance(chrono::Duration::seconds(31));
    h.ack(&waits).await;
    assert_none_held(&held(&h).await);
    running.stop().await.unwrap();
    check_but(&mut h, TOPIC, at);
}

#[tokio::test(start_paused = true)]
async fn a_worker_is_held_from_the_start_and_takes_its_note_once_it_can_be_read() {
    let mut w = W::new().await;
    w.roles.answers(quiet());
    let hub = writer(&w.h);
    let mut doc = json!({"seat":worker("impl"),"repo":"demo","issue":12,"asks":malformed(),
        "bindings":[{"number":1,"host":PLAYED_HOST,"account":"login","model":"model-a",
            "step":"dec-impl-1","request":"r"}]});
    let at = hub.doc_create(DOC, doc.clone()).await.unwrap();
    let running = w.start().await;
    let work = w.assign("work").await;
    let plain = w.h.send("plain").await;
    w.h.ack(&plain).await;
    assert_eq!(notes_of(&w.roles.runs()), [json!("plain")]);
    assert_held(&held(&w.h).await, "worker.impl.demo.12", at);
    w.roles.answers(wrote(H1));
    doc["asks"] = json!([]);
    hub.doc_update(DOC, doc, at).await.unwrap();
    w.beats(1).await;
    w.h.ack(&work).await;
    assert_none_held(&held(&w.h).await);
    running.stop().await.unwrap();
    check_but(&mut w.h, DOC, at);
    w.check_turns();
}

/// The document of a worker that is served here goes bad under its bridge.
#[tokio::test(start_paused = true)]
async fn a_served_worker_is_held_while_its_document_cannot_be_read() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    w.amend(PLAYED_HOST, DOC, |d| d["asks"] = malformed()).await;
    let bad = writer(&w.h).doc_get(DOC).await.unwrap().unwrap().revision;
    w.roles.answers(quiet());
    w.beats(1).await;
    let plain = w.h.send("plain").await;
    w.h.ack(&plain).await;
    assert_held(&held(&w.h).await, "worker.impl.demo.12", bad);
    let second = w.assign("second").await;
    w.beats(1).await;
    assert_eq!(w.roles.runs().len(), 2);
    let live = writer(&w.h).doc_get(DOC).await.unwrap().unwrap();
    assert_eq!(live.revision, bad);
    w.roles.answers(wrote(H2));
    w.amend(PLAYED_HOST, DOC, |d| d["asks"] = json!([])).await;
    w.beats(1).await;
    w.h.ack(&second).await;
    assert_none_held(&held(&w.h).await);
    running.stop().await.unwrap();
    check_but(&mut w.h, DOC, bad);
    w.check_turns();
}

/// The document of a control seat that is served here goes bad under its bridge.
#[tokio::test(start_paused = true)]
async fn a_served_control_seat_is_held_alone_and_served_on() {
    let mut h = H::new(json!([])).await;
    h.change(with_other(json!([]))).await;
    let hub = writer(&h);
    let running = h.start().await;
    h.state("idle", None).await;
    let live = hub.doc_get(SEAT).await.unwrap().unwrap();
    let mut doc = live.value;
    doc["asks"] = malformed();
    let at = hub
        .doc_update(SEAT, doc.clone(), live.revision)
        .await
        .unwrap();
    h.p.clock.advance(chrono::Duration::seconds(31));
    let waits = h.send("waits").await;
    let goes = send_other(&h, "goes").await;
    h.ack(&goes).await;
    assert_held(&held(&h).await, "control.desk", at);
    assert!(!h.p.hub.events(&waits).contains(&Ev::Ack));
    let live = hub.doc_get(SEAT).await.unwrap().unwrap();
    assert_eq!(live.revision, at);
    doc["asks"] = json!([]);
    hub.doc_update(SEAT, doc, at).await.unwrap();
    h.p.clock.advance(chrono::Duration::seconds(31));
    h.ack(&waits).await;
    assert_none_held(&held(&h).await);
    running.stop().await.unwrap();
    check_but(&mut h, SEAT, at);
}

/// What the contract takes and a start could not send or state again is found before
/// the seat is claimed.
#[tokio::test(start_paused = true)]
async fn a_control_seat_that_no_start_could_recover_is_not_claimed() {
    let id = "20261219T120000Z-first-desk-1";
    let start = json!({"id":"20261219T120000Z-first-desk-2","started_at":"20261219T120000Z",
        "seat":desk(),"phase":"started","notes":[{"id":"gone"}],"can_write":false,
        "host":"first","family":"claude"});
    let end = example("evt.bridge.turn.v2.examples/ok/ended.json");
    for (field, bad) in [
        (
            "asks",
            json!([{"id":"req-0123abcd","kind":"build","request":{}}]),
        ),
        (
            "turn",
            json!({"id":id,"started_at":"20261219T120000Z","notes":["gone"],"end_id":"end",
                "start":start}),
        ),
        (
            "turns",
            json!([{"id":"evt-0012-7c1e","body":end,"model_ran":true,"published":false}]),
        ),
    ] {
        let mut h = H::new(json!([])).await;
        h.change(with_other(json!([]))).await;
        let hub = writer(&h);
        let good = json!({"seat":desk(),"serving":PLAYED_HOST});
        let mut doc = good.clone();
        doc[field] = bad;
        let at = hub.doc_create(SEAT, doc).await.unwrap();
        let running = h.start().await;
        let waits = h.send("waits").await;
        let goes = send_other(&h, "goes").await;
        h.ack(&goes).await;
        assert_held(&held(&h).await, "control.desk", at);
        let live = hub.doc_get(SEAT).await.unwrap().unwrap();
        assert_eq!(live.revision, at, "{field}");
        hub.doc_update(SEAT, good, at).await.unwrap();
        h.p.clock.advance(chrono::Duration::seconds(31));
        h.ack(&waits).await;
        assert_none_held(&held(&h).await);
        running.stop().await.unwrap();
        h.check();
    }
}

/// A topic's document goes bad, and loses the turn, while that turn runs. Its result is
/// written once the document has the turn again.
#[tokio::test(start_paused = true)]
async fn a_topics_result_waits_for_its_document_and_its_control_seat_does_not() {
    let mut w = W::new().await;
    w.roles.answers(quiet());
    w.roles.hold(1);
    w.roles.pipes_reply(1);
    let running = w.start().await;
    let long = w.h.send_task("long").await;
    // Its preparation is accepted, and it waits for a decision.
    let reply = w.roles.replied(1).await;
    assert!(reply["accepted"].is_object(), "{reply}");
    let good = w.h.doc(TOPIC).await;
    w.amend(PLAYED_HOST, TOPIC, |d| {
        d.as_object_mut().unwrap().remove("turn");
        d["asks"] = malformed();
    })
    .await;
    let bad = writer(&w.h).doc_get(TOPIC).await.unwrap().unwrap().revision;
    w.end_turn(&good["turn"]["id"]).await;
    let plain = w.h.send("plain").await;
    w.h.ack(&plain).await;
    assert_held(&held(&w.h).await, "topic.desk.demo.12", bad);
    let live = writer(&w.h).doc_get(TOPIC).await.unwrap().unwrap();
    assert_eq!(live.revision, bad);
    assert!(!w.h.p.hub.events(&long).contains(&Ev::Ack));
    w.amend(PLAYED_HOST, TOPIC, |d| *d = good).await;
    w.beats(1).await;
    w.h.ack(&long).await;
    let doc = w.until(TOPIC, |d| d["turns"][0]["published"] == true).await;
    assert_eq!(doc["turns"][0]["body"]["outcome"], "clean");
    assert_eq!(w.roles.runs().len(), 2);
    assert_none_held(&held(&w.h).await);
    running.stop().await.unwrap();
    check_but(&mut w.h, TOPIC, bad);
    w.check_turns();
}

/// A document that cannot be read says nothing of a clearing: no note is dropped by it.
#[tokio::test(start_paused = true)]
async fn a_drained_worker_that_cannot_be_read_drops_no_note() {
    let mut w = W::new().await;
    w.roles.answers(quiet());
    let hub = writer(&w.h);
    let mut doc = json!({"seat":worker("impl"),"repo":"demo","issue":12,"asks":malformed(),
        "cleared":true,"cleared_by":{"revision":1,"drained":true},
        "bindings":[{"number":1,"host":PLAYED_HOST,"account":"login","model":"model-a",
            "step":"dec-impl-1","request":"r","released":true}]});
    let at = hub.doc_create(DOC, doc.clone()).await.unwrap();
    let running = w.start().await;
    let late = w.assign("late").await;
    w.beats(1).await;
    let plain = w.h.send("plain").await;
    w.h.ack(&plain).await;
    assert_held(&held(&w.h).await, "worker.impl.demo.12", at);
    let note = "doc.bridge.note.late";
    assert!(hub.doc_get(note).await.unwrap().is_none());
    doc["asks"] = json!([]);
    hub.doc_update(DOC, doc, at).await.unwrap();
    w.beats(3).await;
    w.h.ack(&late).await;
    assert_eq!(w.h.doc(note).await["end"]["kind"], "drop");
    assert_none_held(&held(&w.h).await);
    running.stop().await.unwrap();
    check_but(&mut w.h, DOC, at);
}
