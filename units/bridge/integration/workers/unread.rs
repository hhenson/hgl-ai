//! A seat's document that cannot be read holds that seat alone (hgl-ai#4393).
use super::*;
use hgl_ai_kit::Hub;
use std::sync::Arc;

#[path = "renew.rs"]
mod renew;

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
    let own = format!("{document} at {}: doc.bridge.seat.v3: ", at.0);
    assert!(
        matches!(found.as_slice(), [one] if one.starts_with(&own)),
        "{found:#?}"
    );
}

/// A start that prepared nothing, of a turn of the seat `seat` on the note `gone`.
fn began(id: &str, seat: &Value) -> Value {
    let mut start = json!({"id":id,"started_at":"20261219T120000Z","seat":seat,"phase":"started",
        "notes":[{"id":"gone"}],"can_write":false,"host":PLAYED_HOST,"family":null});
    if seat["kind"] == "topic" {
        start["binding"] = json!(1);
    }
    start
}

/// The end of the turn that `start` states, as a restart writes it.
fn cut(start: &Value) -> Value {
    let mut end = start.clone();
    for (key, value) in [
        ("phase", json!("failed")),
        ("ended_at", json!("20261219T120100Z")),
        ("duration_ms", json!(60000)),
        ("outcome", json!("failed")),
        ("ending", json!({"kind":"restart"})),
    ] {
        end[key] = value;
    }
    end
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

/// The first look at the document of a turn cut short fails, so nobody knows yet which
/// turn has the tree. Nothing starts there, and once it can be read the tree is freed
/// before the round end runs (hgl-ai#5032).
#[tokio::test(start_paused = true)]
async fn a_cut_turns_tree_is_freed_once_its_document_can_be_read() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    w.roles.hold(1);
    w.assign("cut").await;
    let doc = w.until(DOC, |d| d.get("turn").is_some()).await;
    let cut = doc["turn"]["id"].clone();
    w.h.p
        .hub
        .until(|hub| !messages(hub, "evt.bridge.turn").is_empty())
        .await;
    running.stop().await.unwrap();

    let hub = writer(&w.h);
    let good = hub.doc_get(DOC).await.unwrap().unwrap();
    let mut bad = good.value.clone();
    bad["asks"] = malformed();
    let at = hub.doc_update(DOC, bad, good.revision).await.unwrap();
    let busy = json!({"error":"another command holds the place lock","code":"in-use"});
    let (tree, mut asks) = frees(vec![(1, busy)]);
    w.h.opts.played_tree = Some(tree);
    std::fs::remove_file(w.roles.0.join("hold.1")).unwrap();
    let before = w.roles.runs().len();
    for run in [1, 2] {
        w.roles.answer(run, alone(H1));
    }
    let running = w.start().await;
    w.beats(1).await;
    assert_held(&held(&w.h).await, "worker.impl.demo.12", at);
    assert!(asks.borrow().is_empty());
    assert_eq!(w.roles.runs().len(), before);

    hub.doc_update(DOC, good.value, at).await.unwrap();
    w.beats(1).await;
    asks.wait_for(|all| all.len() == 1).await.unwrap();
    assert_none_held(&held(&w.h).await);
    // The loop goes on meanwhile, and nothing starts in the tree.
    w.bind("review", 1).await;
    assert!(w.h.doc(DOC).await["turn"].get("first").is_none());
    assert_eq!(w.roles.runs().len(), before);
    w.beats(1).await;
    w.until(DOC, |d| d["turns"][0]["owed"]["done"]["published"] == true)
        .await;
    let asked = asks.borrow().clone();
    assert_eq!(asked.len(), 2);
    assert!(
        asked.iter().all(|ask| ask["user"]["turn"] == cut),
        "{asked:?}"
    );
    running.stop().await.unwrap();
    check_but(&mut w.h, DOC, at);
    w.check_turns();
}

/// A contract read has a place in the task's tree, which its implementor's document names
/// (hgl-ai#2691). It waits until that can be read. An assignment that takes no place goes.
#[tokio::test(start_paused = true)]
async fn a_contract_read_waits_until_the_implementors_document_can_be_read() {
    let mut w = W::new().await;
    w.h.change(control_rules("designer")).await;
    let hub = writer(&w.h);
    let mut doc = json!({"seat":worker("impl"),"repo":"demo","issue":12,"asks":malformed(),
        "bindings":[{"number":1,"host":PLAYED_HOST,"model":"model-a","account":"login",
            "step":"dec-impl-1","request":"r"}]});
    let at = hub.doc_create(DOC, doc.clone()).await.unwrap();
    w.roles.answers(quiet());
    let running = w.start().await;
    let note = Draft::new("note.assign", json!({"text":"Look."})).id("goes");
    let to = Seat::Topic {
        name: "designer".into(),
        repo: "demo".into(),
        issue: 12,
    };
    let coordinator = w.h.p.connect("coordinator");
    let goes = coordinator.send_note_to(&to, note.about(demo())).await;
    w.h.ack(&goes.unwrap().place).await;
    assert_eq!(notes_of(&w.roles.runs()), ["goes"]);
    let read = ask_read(&w, "read-41-7-demo-12").await;
    w.taken("note-read-41-7-demo-12").await;
    w.beats(1).await;
    assert_eq!(w.roles.runs().len(), 1);
    assert!(!w.h.p.hub.events(&read).contains(&Ev::Ack));
    doc["asks"] = json!([]);
    hub.doc_update(DOC, doc, at).await.unwrap();
    w.beats(1).await;
    w.h.ack(&read).await;
    assert_eq!(
        notes_of(&w.roles.runs()),
        ["goes", "note-read-41-7-demo-12"]
    );
    running.stop().await.unwrap();
    check_but(&mut w.h, DOC, at);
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

/// A report can have come while the worker's inbox was closed. Its asker is told that none
/// came only once every note that came meanwhile must be here.
#[tokio::test(start_paused = true)]
async fn a_worker_that_was_held_is_not_told_at_once_that_no_report_came() {
    let mut w = W::new().await;
    w.h.opts.tuning.helper_report_s = 60;
    w.roles.answers(quiet());
    let running = w.start().await;
    w.bind("impl", 1).await;
    unreported::ask_for_a_debugger(&w, DOC).await;
    let good = w.h.doc(DOC).await["asks"].clone();
    w.amend(PLAYED_HOST, DOC, |d| d["asks"] = malformed()).await;
    let bad = writer(&w.h).doc_get(DOC).await.unwrap().unwrap().revision;
    w.beats(3).await;
    assert_held(&held(&w.h).await, "worker.impl.demo.12", bad);
    w.amend(PLAYED_HOST, DOC, |d| d["asks"] = good).await;
    w.beats(1).await;
    // The turn of this note starts after that beat is over.
    let plain = w.h.send("plain").await;
    w.h.ack(&plain).await;
    assert_none_held(&held(&w.h).await);
    assert!(unreported::words(&w.h.p.hub).is_empty());
    // Ten beats are longer than an acknowledgement wait, and none is missed.
    w.beats(10).await;
    w.h.p
        .hub
        .until(|hub| !unreported::words(hub).is_empty())
        .await;
    let sent = unreported::words(&w.h.p.hub).remove(0);
    w.h.ack(&sent.place).await;
    running.stop().await.unwrap();
    check_but(&mut w.h, DOC, bad);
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
    // Whoever repairs it adds an end that nobody stated, and a topic with one of its own.
    let to = json!({"kind":"topic","name":"desk","repo":"demo","issue":12});
    let owed = |id: &str, seat: &Value| {
        let body = cut(&began("20261219T120000Z-first-1", seat));
        json!([{"id":id,"body":body,"model_ran":false,"published":false}])
    };
    let topic = json!({"seat":to,"repo":"demo","issue":12,"turns":owed("evt-topic", &to),
        "bindings":[{"number":1,"host":PLAYED_HOST,"account":"login","model":"model-a",
            "step":"s","request":"r"}]});
    hub.doc_create(TOPIC, topic).await.unwrap();
    doc["asks"] = json!([]);
    doc["topics"] = json!([to]);
    doc["turns"] = owed("evt-owed", &desk());
    hub.doc_update(SEAT, doc, at).await.unwrap();
    h.p.clock.advance(chrono::Duration::seconds(31));
    h.ack(&waits).await;
    assert_none_held(&held(&h).await);
    let turns = h.events("evt.bridge.turn");
    let place = |id: &str| turns.iter().position(|e| e.env.id == id).unwrap();
    let next = turns
        .iter()
        .position(|e| e.body["notes"][0]["id"] == "waits");
    assert!(Some(place("evt-owed")) < next && Some(place("evt-topic")) < next);
    running.stop().await.unwrap();
    check_but(&mut h, SEAT, at);
}

/// What the contract takes and a start could not send or state again is found before
/// the seat is claimed.
#[tokio::test(start_paused = true)]
async fn a_control_seat_that_no_start_could_recover_is_not_claimed() {
    let _tree = scope::shared(&contracts(), false);
    let id = "20261219T120000Z-first-desk-1";
    let start = json!({"id":"20261219T120000Z-first-desk-2","started_at":"20261219T120000Z",
        "seat":desk(),"phase":"started","notes":[{"id":"gone"}],"can_write":false,
        "host":"first","family":"claude"});
    let end = example("evt.bridge.turn.v2.examples/ok/ended.json");
    let turn = json!({"id":id,"started_at":"20261219T120000Z","notes":["gone"],"end_id":"end"});
    let mut undated = turn.clone();
    undated["start"] = began(id, &desk());
    undated["started_at"] = json!("20260230T120000Z");
    let mut foreign = turn.clone();
    foreign["notice"] = json!({"note":"else","seat":desk(),"state":"taken"});
    let run = json!({"repo":"demo","id":"20261218-170500-9c2e41","kind":"custom",
        "build":"20261127-083000-3fa9c1","steps":["unit"],"notify":"desk"});
    let ask = json!({"id":"test-y","kind":"test","ref":run["id"],
        "task":{"repo":"demo","issue":12},"request":{"sender":"other","role":"designer",
            "about":{"repo":"demo","issue":12,"ask":"test-y"},"body":run}});
    for (field, bad) in [
        ("turn", undated),
        ("turn", foreign),
        ("asks", json!([ask])),
        ("topics", json!([worker("impl")])),
        (
            "topics",
            json!([{"kind":"topic","name":"other","repo":"demo","issue":12}]),
        ),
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

/// The contract takes these too. The turn of the first two was admitted and prepared
/// nothing, so its start is stated with its end. Then a run alone with no start, and one
/// of a turn that owes no round end. The last holds another seat's start.
#[tokio::test(start_paused = true)]
async fn a_topic_that_no_start_could_recover_is_held_alone() {
    let _tree = scope::shared(&contracts(), false);
    let id = "20261219T120000Z-first-1";
    let to = json!({"kind":"topic","name":"desk","repo":"demo","issue":12});
    let turn = json!({"id":id,"started_at":"20261219T120000Z","notes":["gone"],"end_id":"end",
        "binding":1});
    let mut unstarted = turn.clone();
    unstarted["start"] = json!("bad");
    let mut undated = turn.clone();
    undated["started_at"] = json!("20260230T120000Z");
    let mut alone = json!({"id":"20261219T120000Z-first-2","started_at":"20261219T120000Z",
        "notes":[],"end_id":"end-2","binding":1});
    let mut half = turn.clone();
    half["start"] = began(id, &to);
    let mut unowed = half.clone();
    half["round"] = json!(true);
    half["first"] = alone.clone();
    alone["start"] = began("20261219T120000Z-first-2", &to);
    alone["start"]["notes"] = json!([]);
    unowed["first"] = alone;
    let mut else_began = turn.clone();
    let other = json!({"kind":"topic","name":"other","repo":"demo","issue":12});
    else_began["start"] = began(id, &other);
    let row = json!([{"id":"end","body":cut(&began(id, &to)),"model_ran":false,
        "published":false,"began":else_began}]);
    for (field, bad) in [
        ("turn", unstarted),
        ("turn", undated),
        ("turn", half),
        ("turn", unowed),
        ("turns", row),
    ] {
        let mut h = H::new(json!([])).await;
        let hub = writer(&h);
        let own = json!({"seat":desk(),"asks":[],"topics":[to]});
        hub.doc_create(SEAT, own).await.unwrap();
        let note = json!({"note":"gone","seat":to,"end":{"kind":"turn","turn":id}});
        let key = "doc.bridge.note.gone";
        hub.doc_create(key, note).await.unwrap();
        let good = json!({"seat":to,"repo":"demo","issue":12,"turns":[],"bindings":[]});
        let mut doc = good.clone();
        doc[field] = bad;
        let at = hub.doc_create(TOPIC, doc).await.unwrap();
        let running = h.start().await;
        let waits = h.send_task("waits").await;
        let goes = h.send("goes").await;
        h.ack(&goes).await;
        assert_held(&held(&h).await, "topic.desk.demo.12", at);
        let live = hub.doc_get(TOPIC).await.unwrap().unwrap();
        assert_eq!(live.revision, at, "{field}");
        hub.doc_update(TOPIC, good, at).await.unwrap();
        h.p.clock.advance(chrono::Duration::seconds(31));
        h.ack(&waits).await;
        assert_none_held(&held(&h).await);
        running.stop().await.unwrap();
        h.check();
    }
}

/// Whoever repairs a topic's document decides the end of its turn there. That end is out
/// before the turn's note goes.
#[tokio::test(start_paused = true)]
async fn an_end_that_a_repair_wrote_is_stated_before_the_note_goes() {
    let mut w = W::new().await;
    w.roles.answers(quiet());
    w.roles.hold(1);
    w.roles.pipes_reply(1);
    let running = w.start().await;
    let long = w.h.send_task("long").await;
    let reply = w.roles.replied(&w.h.p.hub, 1).await;
    assert!(reply["accepted"].is_object(), "{reply}");
    let good = w.h.doc(TOPIC).await;
    w.amend(PLAYED_HOST, TOPIC, |d| d["asks"] = malformed())
        .await;
    let bad = writer(&w.h).doc_get(TOPIC).await.unwrap().unwrap().revision;
    w.end_turn(&good["turn"]["id"]).await;
    let plain = w.h.send("plain").await;
    w.h.ack(&plain).await;
    assert_held(&held(&w.h).await, "topic.desk.demo.12", bad);
    let mut start = began(good["turn"]["id"].as_str().unwrap(), &good["seat"]);
    start["notes"][0]["id"] = json!("long");
    let end = json!({"id":good["turn"]["end_id"],"body":cut(&start),"model_ran":false,
        "published":false});
    w.amend(PLAYED_HOST, TOPIC, |d| {
        *d = good.clone();
        d.as_object_mut().unwrap().remove("turn");
        d["turns"] = json!([end]);
    })
    .await;
    // The end is out, and its mark is not written yet.
    let mark = w.h.p.hub.gate(&format!("put:{TOPIC}"));
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    mark.reached().await;
    assert!(!w.h.p.hub.events(&long).contains(&Ev::Ack));
    mark.open();
    w.h.ack(&long).await;
    let turns = w.h.events("evt.bridge.turn");
    let stated = turns.iter().filter(|e| good["turn"]["end_id"] == e.env.id);
    let stated: Vec<_> = stated.map(|e| e.body.clone()).collect();
    assert_eq!(stated, [cut(&start)]);
    assert_none_held(&held(&w.h).await);
    running.stop().await.unwrap();
    check_but(&mut w.h, TOPIC, bad);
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
    let reply = w.roles.replied(&w.h.p.hub, 1).await;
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

/// The role moves while the end of a topic's turn is kept from its document. Nothing starts
/// at the new place before that end is on record: another host does not get the lease, and
/// this one does not go on under another model, nor where the role is back by then
/// (hgl-ai#7336).
#[tokio::test(start_paused = true)]
async fn a_move_waits_for_the_end_that_a_topics_document_keeps_out() {
    use crate::place::{at, first_place, put, second_place};
    let same_host = json!({"account":"login","model":"model-b","host":PLAYED_HOST});
    for (place, back) in [
        (second_place(), false),
        (same_host.clone(), false),
        (second_place(), true),
        (same_host, true),
        // As where the watch gave the last of several moves alone.
        (first_place(), false),
    ] {
        let mut w = W::new().await;
        put(&w.h.p, at(1, first_place())).await;
        w.roles.answers(quiet());
        w.roles.hold(1);
        w.roles.pipes_reply(1);
        let running = w.start().await;
        let (second, theirs) = w.second().await;
        theirs.answers(quiet());
        let long = w.h.send_task("long").await;
        let reply = w.roles.replied(&w.h.p.hub, 1).await;
        assert!(reply["accepted"].is_object(), "{reply}");
        w.amend(PLAYED_HOST, TOPIC, |d| d["asks"] = malformed())
            .await;
        let bad = writer(&w.h).doc_get(TOPIC).await.unwrap().unwrap();
        w.end_turn(&bad.value["turn"]["id"]).await;
        put(&w.h.p, at(2, place.clone())).await;
        let mut place = place;
        if back {
            // The bridge has taken the move, and the role comes back before the repair.
            w.beats(1).await;
            place = first_place();
            put(&w.h.p, at(3, place.clone())).await;
        }
        let next = w.h.send("next").await;
        // Longer than a lease.
        w.beats(4).await;
        assert_eq!(w.h.record().await["serving"], PLAYED_HOST);
        assert_eq!(w.roles.runs().len() + theirs.runs().len(), 1);
        if place["host"] == PLAYED_HOST {
            let said = w.seats("held").pop().unwrap();
            let why = said["held"]["reason"].as_str().unwrap();
            assert!(why.contains("no end on record"), "{why}");
        }
        w.amend(PLAYED_HOST, TOPIC, |d| {
            d.as_object_mut().unwrap().remove("asks");
        })
        .await;
        w.beats(1).await;
        w.h.ack(&long).await;
        let doc = w.until(TOPIC, |d| d["turns"][0]["published"] == true).await;
        assert_eq!(doc["turns"][0]["body"]["outcome"], "clean");
        assert_eq!(doc["turns"][0]["body"]["host"], PLAYED_HOST);
        w.beats(2).await;
        w.h.ack(&next).await;
        let there = [&w.roles, &theirs][usize::from(place["host"] != PLAYED_HOST)].runs();
        let bound = &there.last().unwrap()["binding"];
        assert_eq!(bound["account"], place["account"]);
        assert_eq!(bound["model"], place["model"]);
        assert_eq!(w.roles.runs().len() + theirs.runs().len(), 2);
        let ends = w.turns("ended");
        assert_eq!(ends[0].body["notes"][0]["id"], "long");
        assert_eq!(ends[1].body["notes"][0]["id"], "next");
        running.stop().await.unwrap();
        second.stop().await.unwrap();
        check_but(&mut w.h, TOPIC, bad.revision);
        w.check_turns();
    }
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
