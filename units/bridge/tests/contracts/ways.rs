//! The ways out (design/v3/3-contracts.md, "The way out"), each from the state
//! in which its work stands still to that work going on. An override is asked
//! as the operator asks it, by a request to the hub.
use super::*;
use tokio::task::JoinHandle;

/// Bound an event wait independently of the paused Tokio clock.
async fn await_way<T>(operation: &str, event: impl std::future::Future<Output = T>) -> T {
    const LIMIT: std::time::Duration = std::time::Duration::from_secs(90);
    let (cancel, cancelled) = std::sync::mpsc::channel::<()>();
    let (expired, watchdog) = tokio::sync::oneshot::channel();
    let _ = std::thread::spawn(move || {
        // test-sleeps: exception: real-time hang guard for a paused contract event wait
        if cancelled.recv_timeout(LIMIT) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
            let _ = expired.send(());
        }
    });
    let result = tokio::select! {
        biased;
        value = event => value,
        _ = watchdog => panic!("waiting for {operation} exceeded {LIMIT:?}"),
    };
    drop(cancel);
    result
}

/// Notes for `to` from a unit whose notes an operator may move.
async fn note(h: &H, to: &Seat, id: &str) -> Place {
    note_about(h, to, id, demo()).await
}

async fn note_about(h: &H, to: &Seat, id: &str, about: kit::About) -> Place {
    let hub = h.p.connect(&h.p.identity("builder"));
    let note = Draft::new("note.assign", json!({"text":id}))
        .id(id)
        .about(about);
    hub.send_note_to(to, note).await.unwrap().place
}

fn seat(name: &str) -> Seat {
    Seat::Control { name: name.into() }
}

pub(super) fn override_of(way: &str, item: Value) -> Value {
    json!({"way":way,"item":item,"reason":"it stands still"})
}

pub(super) fn at(id: &str, at: impl Into<Value>) -> Value {
    json!({"id":id,"at":at.into()})
}

/// Ask for a way as the request `id`. Its reply, once there is one.
fn ask(h: &H, id: &str, body: Value) -> JoinHandle<Value> {
    let v = if body["way"] == "seat-renew" { 2 } else { 1 };
    let hub = h.p.connect("operator");
    let until = h.p.clock.now() + chrono::Duration::hours(1);
    let draft = Draft::new("req.bridge.override", body).v(v).id(id);
    tokio::spawn(async move {
        match hub.request(draft, until).await.unwrap() {
            Answer::Reply(m) => m.body,
            Answer::NoAnswer { .. } => panic!("no answer"),
        }
    })
}

/// One beat of the bridge: it writes the lease of its control seat.
async fn beat(h: &H) {
    let leases = |hub: &MemoryHub| hub.writes().iter().filter(|w| w.name == SEAT).count();
    let seen = leases(&h.p.hub);
    h.p.clock.advance(chrono::Duration::seconds(31));
    h.p.hub.until(|hub| leases(hub) > seen).await;
}

/// The reply of a way that waits for a beat, or is asked again at one.
async fn answer(h: &H, mut asked: JoinHandle<Value>) -> Value {
    loop {
        tokio::select! {
            biased;
            reply = &mut asked => return reply.unwrap(),
            () = beat(h) => {}
        }
    }
}

/// Ask for a way that is done. Its record.
pub(super) async fn done(h: &H, id: &str, body: Value) -> Value {
    let reply = answer(h, ask(h, id, body)).await;
    assert_eq!(reply["state"], "done", "{reply}");
    record(h, id).await
}

pub(super) async fn refused(h: &H, id: &str, body: Value) -> String {
    let reply = answer(h, ask(h, id, body)).await;
    assert_eq!(reply["state"], "refused", "{reply}");
    reply["reason"].as_str().unwrap().to_owned()
}

/// Wait for a write of a document that `ready` takes.
async fn wrote_doc(h: &H, name: &str, ready: impl Fn(&Value) -> bool) {
    let found = |hub: &MemoryHub| {
        let writes = hub.writes();
        writes.iter().any(|w| w.name == name && ready(&w.value))
    };
    h.p.hub.until(found).await;
}

fn note_doc(id: &str) -> String {
    format!("doc.bridge.note.{id}")
}

/// The override's record and event, by its request.
async fn record(h: &H, request: &str) -> Value {
    let events = h.events("evt.bridge.override");
    let mine: Vec<_> = events
        .iter()
        .filter(|e| e.body["request"] == request)
        .collect();
    assert_eq!(mine.len(), 1, "{request}");
    mine[0].body.clone()
}

/// The row that health has for the notes that wait.
async fn listed(h: &H) -> String {
    let hub = h.p.connect("operator");
    let until = h.p.clock.now() + chrono::Duration::hours(1);
    let draft = Draft::new("req.bridge.health", json!({}));
    let Answer::Reply(m) = hub.request(draft, until).await.unwrap() else {
        panic!("no answer")
    };
    let checks = m.body["value"]["checks"].as_array().unwrap().clone();
    let row = checks.iter().find(|c| c["name"] == "notes").unwrap();
    row.to_string()
}

fn with_deputy(holds: Value) -> Value {
    let mut rules = rules(holds);
    let deputy = json!({"name":"deputy","role":"designer","model":"model-a","account":"login"});
    rules["seat"].as_array_mut().unwrap().push(deputy);
    rules
}

fn hold_all() -> Value {
    let mut hold = hold();
    hold.as_object_mut().unwrap().remove("seats");
    hold
}

fn held_workers() -> Value {
    let mut rules = worker_rules();
    rules["dispatch_hold"] = json!({"holds":[hold_all()]});
    rules
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn deliver_takes_one_note_past_the_hold_of_a_control_seat() {
    let mut h = H::new(json!([hold()])).await;
    let running = h.start().await;
    let first = h.send("first").await;
    let second = h.send("second").await;
    h.state("held", Some(2)).await;
    beat(&h).await;
    let row = listed(&h).await;
    for part in [
        "desk: held by hold 7 (maintenance)",
        "first --at none",
        "second --at none",
        "hgl-ai bridge override deliver|move|drop NOTE --at REVISION --reason REASON",
    ] {
        assert!(row.contains(part), "{row}");
    }
    let body = override_of("deliver", at("second", "none"));
    let asked = ask(&h, "r1", body.clone());
    wrote_doc(&h, &note_doc("second"), |d| {
        d["overrides"][0]["way"] == "deliver"
    })
    .await;
    beat(&h).await;
    h.ack(&second).await;
    let reply = answer(&h, asked).await;
    assert_eq!(reply["state"], "done", "{reply}");
    let doc = h.doc(&note_doc("second")).await;
    assert_eq!(doc["end"]["kind"], "turn");
    assert_eq!(
        doc["overrides"],
        json!([{"request":"r1","way":"deliver","outcome":"done"}])
    );
    let record = record(&h, "r1").await;
    assert_eq!(record["before"], Value::Null);
    assert_eq!(record["set_aside"][0], "the dispatch hold of desk");
    // Once: the other note waits on, and the request asked again acts no more.
    let again = answer(&h, ask(&h, "r1", body)).await;
    assert_eq!(again["state"], "done", "{again}");
    beat(&h).await;
    assert_eq!(h.roles.runs().len(), 1);
    assert!(!h.p.hub.events(&first).contains(&Ev::Ack));
    running.stop().await.unwrap();
    h.check();
}

/// A note about a task, which goes to the seat's topic.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn deliver_takes_one_note_of_a_topic_past_its_hold() {
    let mut h = H::new(json!([hold()])).await;
    let running = h.start().await;
    let first = h.send_task("first").await;
    let second = h.send_task("second").await;
    h.state("held", Some(2)).await;
    done(&h, "r1", override_of("deliver", at("second", "none"))).await;
    h.ack(&second).await;
    let doc = h.doc(TOPIC).await;
    assert_eq!(doc["turns"][0]["body"]["notes"][0]["id"], "second");
    assert_eq!(h.roles.runs().len(), 1);
    assert!(!h.p.hub.events(&first).contains(&Ev::Ack));
    running.stop().await.unwrap();
    h.check();
}

/// A hold of the control seat keeps an old note while its task is closed, opened again
/// and bound anew (hgl-ai#4612). `delivered`: the operator lets the closure and the new
/// life's sign-off pass it. Else all three wait for the end of the hold.
async fn old_note_held_into_the_next_life(delivered: bool) {
    let mut w = W::new().await;
    let running = await_way("bridge startup", w.start()).await;
    await_way(
        "first worker life to clear",
        w.live_and_clear(here("impl", 1), "closed"),
    )
    .await;
    let open = w.h.send_task("open").await;
    await_way("open note acknowledgement", w.h.ack(&open)).await;
    let mut held = worker_rules();
    held["dispatch_hold"] = json!({"holds":[hold()]});
    w.h.change(held).await;
    await_way("desk hold", w.h.state("held", None)).await;
    let ran = w.roles.runs().len();
    let old = w.h.send_task("old").await;
    let coordinator = w.h.p.connect("coordinator");
    let send = async |kind: &str, id: &str| {
        let note = Draft::new(kind, json!({"text":id})).id(id).about(demo());
        coordinator.send_note("desk", note).await.unwrap().place
    };
    let closed = send("note.closed", "desk-closed").await;
    await_way("two held notes", w.h.state("held", Some(2))).await;
    if delivered {
        // The closure passes the hold and ends the topic, whose clearing drops it with
        // no turn: a `deliver` with no turn is answered as refused.
        let body = override_of("deliver", at("desk-closed", "none"));
        let why = refused(&w.h, "r1", body).await;
        assert!(why.contains("dropped before its turn"), "{why}");
        w.h.ack(&closed).await;
        assert_eq!(w.h.doc(TOPIC).await["cleared"], true);
    }
    let reply = await_way("second worker binding", w.ask(again(here("impl", 2)))).await;
    assert_eq!(reply["state"], "done", "{reply}");
    let sign = send("note.signoff", "sign").await;
    if delivered {
        let taken = |e: &Message| e.body["note"] == "sign" && e.body["state"] == "taken";
        let hub = &w.h.p.hub;
        hub.until(|hub| messages(hub, "evt.bridge.note").iter().any(taken))
            .await;
        done(&w.h, "r2", override_of("deliver", at("sign", "none"))).await;
        w.h.ack(&sign).await;
        assert!(!w.h.p.hub.events(&old).contains(&Ev::Ack));
    } else {
        await_way("three held notes", w.h.state("held", Some(3))).await;
        assert_eq!(w.roles.runs().len(), ran);
    }
    w.h.change(worker_rules()).await;
    for (id, place) in [("old", &old), ("desk-closed", &closed), ("sign", &sign)] {
        await_way(&format!("{id} acknowledgement"), w.h.ack(place)).await;
    }
    // Only the sign-off is of the new life. The old note ran in its own, or not at all.
    let mut runs = w.roles.runs().split_off(ran);
    let last = runs.pop().unwrap();
    assert_eq!(notes_of(std::slice::from_ref(&last)), ["sign"]);
    assert_eq!(last["life"], LIFE);
    assert_eq!(last["binding"]["number"], 2);
    let end = w.h.doc(&note_doc("old")).await["end"].clone();
    if delivered {
        assert!(runs.is_empty(), "{runs:?}");
        assert!(end["cleared"]["revision"].is_u64(), "{end}");
    } else {
        assert_eq!(notes_of(&runs), ["old"]);
        assert!(runs[0].get("life").is_none());
        assert_eq!(runs[0]["binding"]["number"], 1);
        assert_eq!(end["kind"], "turn");
    }
    let doc = w.h.doc(TOPIC).await;
    assert_eq!(doc["life"], LIFE);
    assert!(doc.get("cleared").is_none() && doc.get("ended").is_none());
    await_way("bridge shutdown", running.stop()).await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_note_ahead_of_a_held_closure_takes_no_later_life() {
    old_note_held_into_the_next_life(false).await;
}

/// The topic was cleared before the hold, so the closure behind the note is of the new
/// life, which the note opens. The implementor's own closure has not come yet.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_note_ahead_of_the_next_lifes_closure_opens_a_cleared_topic() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.live_and_clear(here("impl", 1), "closed").await;
    let coordinator = w.h.p.connect("coordinator");
    let send = async |kind: &str, id: &str| {
        let note = Draft::new(kind, json!({"text":id})).id(id).about(demo());
        coordinator.send_note("desk", note).await.unwrap().place
    };
    w.h.ack(&w.h.send_task("open").await).await;
    w.h.ack(&send("note.closed", "desk-closed").await).await;
    let reply = w.ask(again(here("impl", 2))).await;
    assert_eq!(reply["state"], "done", "{reply}");
    let ran = w.roles.runs().len();
    let mut held = worker_rules();
    held["dispatch_hold"] = json!({"holds":[hold()]});
    w.h.change(held).await;
    w.h.state("held", None).await;
    let next = w.h.send_task("next").await;
    let closed = send("note.closed", "desk-closed-again").await;
    w.h.state("held", Some(2)).await;
    assert_eq!(w.roles.runs().len(), ran);
    w.h.change(worker_rules()).await;
    w.h.ack(&next).await;
    w.h.ack(&closed).await;
    let runs = w.roles.runs().split_off(ran);
    assert_eq!(notes_of(&runs), ["next"]);
    assert_eq!(runs[0]["life"], LIFE);
    assert_eq!(runs[0]["binding"]["number"], 2);
    // That closure ended the new life, and not the one before once more.
    let doc = w.h.doc(TOPIC).await;
    assert_eq!(doc["cleared"], true);
    assert_eq!(doc["life"], LIFE);
    assert_eq!(doc["ended"]["seq"], closed.seq);
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_note_that_a_delivered_closure_passed_is_dropped_in_the_next_life() {
    old_note_held_into_the_next_life(true).await;
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn deliver_takes_one_note_of_a_worker_past_its_hold() {
    let mut w = W::new().await;
    w.roles.answers(quiet());
    let running = w.start().await;
    w.bind("impl", 1).await;
    w.h.change(held_workers()).await;
    w.h.state("held", None).await;
    let first = w.assign("first").await;
    let second = w.assign("second").await;
    w.beats(2).await;
    assert!(w.roles.runs().is_empty());
    let row = listed(&w.h).await;
    assert!(row.contains("worker.impl.demo.12: held by hold 7"), "{row}");
    let body = override_of("deliver", at("second", "none"));
    done(&w.h, "r1", body).await;
    w.h.ack(&second).await;
    assert_eq!(notes_of(&w.roles.runs()), ["second"]);
    assert!(!w.h.p.hub.events(&first).contains(&Ev::Ack));
    running.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn deliver_takes_one_note_past_a_login_that_is_signed_out() {
    let mut w = W::new().await;
    let out = json!({"code":"not_signed_in","error":"not signed in"});
    std::fs::write(w.h.opts.data_dir.join("usage.login"), out.to_string()).unwrap();
    // A writer's turn with no round end would owe one, which runs alone after it.
    w.roles.answers(wrote(H1));
    let running = w.start().await;
    w.bind("impl", 1).await;
    let place = w.assign("first").await;
    w.beats(2).await;
    assert!(w.roles.runs().is_empty());
    let row = listed(&w.h).await;
    assert!(row.contains("login login"), "{row}");
    done(&w.h, "r1", override_of("deliver", at("first", "none"))).await;
    w.h.ack(&place).await;
    assert_eq!(notes_of(&w.roles.runs()), ["first"]);
    running.stop().await.unwrap();
    w.check();
}

/// After its answer to a restart hold the bridge starts nothing in this boot,
/// by a way neither. The two ways that start nothing still go.
#[tokio::test(start_paused = true)]
async fn a_stopped_bridge_refuses_to_deliver_and_still_drops() {
    let mut h = H::new(json!([restart()])).await;
    let running = h.start().await;
    h.state("stopped", None).await;
    let place = h.send("first").await;
    h.p.hub
        .until(|hub| !messages(hub, "evt.bridge.note").is_empty())
        .await;
    let why = refused(&h, "r1", override_of("deliver", at("first", "none"))).await;
    assert!(why.contains("restart it, then deliver first anew"), "{why}");
    let now = h.p.hub.writes();
    let now = now.iter().rev().find(|w| w.name == note_doc("first"));
    let now = now.unwrap().revision.0;
    let why = refused(&h, "r2", override_of("drop", at("first", 1))).await;
    assert!(why.contains(&format!("--at {now}")), "{why}");
    done(&h, "r3", override_of("drop", at("first", now))).await;
    beat(&h).await;
    h.ack(&place).await;
    assert!(h.roles.runs().is_empty());
    running.stop().await.unwrap();
    h.check();
}

/// The note that nothing can start is given up, whole and with its reason, and
/// the one behind it goes on.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn drop_gives_a_note_up_and_the_next_one_goes_on() {
    let mut h = H::new(json!([hold()])).await;
    let running = h.start().await;
    let stuck = h.send("stuck").await;
    let next = h.send("next").await;
    h.state("held", Some(2)).await;
    let changed = done(&h, "r1", override_of("drop", at("stuck", "none"))).await;
    assert_eq!(changed["aside"], "stuck");
    beat(&h).await;
    h.ack(&stuck).await;
    let doc = h.doc(&note_doc("stuck")).await;
    assert_eq!(doc["end"]["kind"], "drop");
    assert_eq!(doc["end"]["request"], "r1");
    let kept = h.doc("doc.bridge.aside.stuck").await;
    assert_eq!(kept["message"]["body"]["text"], "private");
    assert!(kept.get("skip").is_none());
    let ended = h.events("evt.bridge.note");
    let ended = ended
        .iter()
        .find(|e| e.body["note"] == "stuck" && e.body["state"] == "ended")
        .unwrap();
    assert_eq!(ended.body["reason"], "it stands still");
    h.change(rules(json!([]))).await;
    h.ack(&next).await;
    assert_eq!(h.roles.runs().len(), 1);
    // It is over for good.
    let why = refused(&h, "r2", override_of("deliver", at("stuck", "none"))).await;
    assert_eq!(why, "stuck waits no longer: it was dropped");
    running.stop().await.unwrap();
    h.check();
}

/// A note's document that cannot be read holds that note alone.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn drop_gets_past_a_document_that_cannot_be_read() {
    let h = H::new(json!([])).await;
    let bad = json!({"note":"bad","seat":"desk"});
    let hub = h.p.connect(&h.p.identity("bridge"));
    let revision = hub.doc_create(&note_doc("bad"), bad.clone()).await.unwrap();
    let running = h.start().await;
    let place = h.send("bad").await;
    let next = h.send("next").await;
    h.ack(&next).await;
    beat(&h).await;
    let row = listed(&h).await;
    let of = format!("bad --at {}", revision.0);
    assert!(
        row.contains("its document cannot be read") && row.contains(&of),
        "{row}"
    );
    let why = refused(&h, "r1", override_of("deliver", at("bad", revision.0))).await;
    assert!(why.contains("hgl-ai bridge override drop bad"), "{why}");
    done(&h, "r2", override_of("drop", at("bad", revision.0))).await;
    beat(&h).await;
    h.ack(&place).await;
    assert_eq!(h.roles.runs().len(), 1);
    assert_eq!(h.doc(&note_doc("bad")).await["end"]["kind"], "drop");
    assert_eq!(record(&h, "r2").await["before"], bad);
    running.stop().await.unwrap();
}

/// The seat that has the note is held. Another one takes it, once, and the
/// first one's wait for the answer that it brings is over.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn move_gives_a_note_and_the_wait_it_answers_to_another_control_seat() {
    let mut h = H::new(json!([])).await;
    h.change(with_deputy(json!([hold()]))).await;
    let bridge = h.p.connect(&h.p.identity("bridge"));
    let ask = json!({"kind":"question","id":"q-0123abcd"});
    let desk = json!({"seat":{"kind":"control","name":"desk"},"asks":[ask]});
    bridge.doc_create(SEAT, desk).await.unwrap();
    let running = h.start().await;
    h.state("held", None).await;
    let owner = h.p.connect(&h.p.identity("owner"));
    let about = kit::About {
        ask: Some("q-0123abcd".into()),
        ..Default::default()
    };
    let said = Draft::new("note.answer", json!({"text":"yes"}))
        .id("one")
        .about(about);
    let place = owner.send_note_to(&seat("desk"), said).await.unwrap().place;
    h.state("held", Some(1)).await;
    let mut body = override_of("move", at("one", "none"));
    body["value"] = json!(seat("deputy"));
    done(&h, "r1", body.clone()).await;
    // The first copy is settled at the beat after the turn that took the note began.
    wrote_doc(&h, &note_doc("one"), |d| d["end"]["kind"] == "turn").await;
    beat(&h).await;
    h.ack(&place).await;
    // The played roles is a process of its own: its run is written by the time that the
    // copy of the turn is settled, at the turn's end.
    let copies = messages(&h.p.hub, "note.control.deputy");
    assert_eq!(copies.len(), 1);
    h.ack(&copies[0].place).await;
    let runs = h.roles.runs();
    assert_eq!(runs.len(), 1);
    let request = &runs[0]["request"];
    assert_eq!(request["seat"], json!(seat("deputy")));
    assert_eq!(request["notes"][0]["note"]["env"]["id"], "one");
    let doc = h.doc(&note_doc("one")).await;
    assert_eq!(doc["seat"], json!(seat("deputy")));
    assert_eq!(doc["moves"][0]["request"], "r1");
    assert_eq!(h.record().await["asks"], json!([]));
    body["value"] = json!(seat("nobody"));
    let why = refused(&h, "r2", body).await;
    assert!(why.contains("waits no longer"), "{why}");
    running.stop().await.unwrap();
    h.check();
}

/// The host of the worker is away. A worker of the same task on this one takes
/// its note, and no worker of another task does.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn move_gives_a_note_of_an_away_host_to_a_worker_of_its_task() {
    let mut w = W::new().await;
    w.roles.answers(quiet());
    let bindings = json!([{"number":1,"host":"second","account":"other","model":"model-b",
        "level":"task-only","proven":true,"step":"seeded"}]);
    let bridge = w.h.p.connect(&w.h.p.identity("bridge"));
    let away = json!({"seat":worker("impl"),"repo":"demo","issue":12,"bindings":bindings});
    bridge.doc_create(DOC, away).await.unwrap();
    let running = w.start().await;
    w.bind("debug", 1).await;
    note(&w.h, &worker("impl"), "one").await;
    w.beats(2).await;
    assert!(w.roles.runs().is_empty());
    let mut body = override_of("move", at("one", "none"));
    body["value"] = json!({"kind":"worker","role":"debug","repo":"demo","issue":13});
    let why = refused(&w.h, "r1", body.clone()).await;
    assert!(why.contains("a worker of another task"), "{why}");
    body["value"] = json!(worker("debug"));
    done(&w.h, "r2", body).await;
    let end = |d: &Value| d["end"]["kind"] == "turn";
    w.until(&note_doc("one"), end).await;
    w.until("doc.bridge.seat.worker.debug.demo.12", |d| {
        d["turns"][0]["published"] == true
    })
    .await;
    let runs = w.roles.runs();
    assert_eq!(notes_of(&runs), ["one"]);
    assert_eq!(runs[0]["seat"], json!(worker("debug")));
    running.stop().await.unwrap();
    w.check();
}

/// Moved away and back before a turn: one turn, at the first seat.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_note_moved_away_and_back_has_one_turn() {
    let mut h = H::new(json!([])).await;
    h.change(with_deputy(json!([hold_all()]))).await;
    let running = await_way("bridge startup", h.start()).await;
    let place = note_about(&h, &seat("desk"), "one", Default::default()).await;
    await_way("one held note", h.state("held", Some(1))).await;
    let mut body = override_of("move", at("one", "none"));
    body["value"] = json!(seat("deputy"));
    let changed = await_way("move to deputy", done(&h, "r1", body.clone())).await;
    body["item"]["at"] = changed["revision"].clone();
    body["value"] = json!(seat("desk"));
    await_way("move back to desk", done(&h, "r2", body)).await;
    await_way("control seat lease write", beat(&h)).await;
    h.change(with_deputy(json!([]))).await;
    await_way("moved note acknowledgement", h.ack(&place)).await;
    await_way("control seat lease write", beat(&h)).await;
    let runs = h.roles.runs();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["request"]["seat"], json!(seat("desk")));
    await_way("bridge shutdown", running.stop()).await.unwrap();
    h.check();
}

/// The reply to a build of the worker, whose host is away, is moved before its
/// turn here. Its wait ends by the proof that its admission would need, also
/// where the turn that asked still runs, and only then does the record say so.
#[tokio::test(start_paused = true)]
async fn move_ends_the_wait_that_its_note_is_proven_to_answer_and_no_other() {
    const BUILD: &str = "20261217-000000-aaaaaa";
    for (replaced, runs) in [(false, false), (false, true), (true, false)] {
        let mut h = H::new(json!([hold_all()])).await;
        // A worker of another host, whose turn runs.
        let (name, mut away) = seeded().remove(1);
        let (to, turn) = (away["seat"].clone(), away["turn"]["id"].clone());
        let task = away["turn"]["start"]["task"].clone();
        let mut row = json!({"kind":"build","id":ASK,"task":task,"ref":BUILD,
            "purpose":"iterate","expected":"build","turn":"20261217T000000Z-gone"});
        if runs {
            row["turn"] = turn;
        }
        away["asks"] = json!([row]);
        let bridge = h.p.connect(&h.p.identity("bridge"));
        // Roles takes each ask that the handoff lists as open.
        let mut handed: Value = serde_json::from_slice(
            &std::fs::read(
                contracts().join("bridge/doc.bridge.handoff.v1.examples/ok/record.json"),
            )
            .unwrap(),
        )
        .unwrap();
        handed["role"]["asked"] = json!([ASK, "q-0123abcd"]);
        let handoff = "doc.bridge.handoff.worker.impl.demo.18";
        let kept = bridge.doc_create(handoff, handed.clone()).await.unwrap();
        away["handoff"] = json!({"revision":kept.0,"turn":handed["role"]["turn"]});
        bridge.doc_create(name, away).await.unwrap();
        let built = builder_wrote(&h.p, &to, ASK, &row, "pass").await;
        if replaced {
            let record = format!("doc.builder.build.{BUILD}");
            replies::amend(&h, "builder", &record, |b| {
                b["replaced"] = json!({"by":"20261217-030000-bbbbbb","override":"override-1"})
            })
            .await;
        }
        let running = h.start().await;
        h.state("held", None).await;
        let about = json!({"repo":"demo","issue":18,"ask":ASK});
        let reply = Draft::new("note.build", built)
            .id("built")
            .about(serde_json::from_value(about).unwrap());
        let builder = h.p.connect(&h.p.identity("builder"));
        let to: Seat = serde_json::from_value(to).unwrap();
        builder.send_note_to(&to, reply).await.unwrap();
        let mut body = override_of("move", at("built", "none"));
        body["value"] = json!(seat("desk"));
        let record = done(&h, "r1", body).await;
        let doc = h.doc(name).await;
        let asks = doc["asks"].clone();
        // The next turn is told of the asks in the seat's document (`ways::tests`).
        assert_eq!(doc["handoff"]["revision"], kept.0);
        let live = bridge.doc_get(handoff).await.unwrap().unwrap();
        assert_eq!((live.revision, live.value), (kept, handed));
        if replaced {
            assert_eq!(asks, json!([row]));
            assert!(record.get("set_aside").is_none(), "{record}");
        } else {
            assert_eq!(asks, json!([]), "runs: {runs}");
            let wait = format!("the wait of worker.impl.demo.18 for {ASK}");
            assert_eq!(record["set_aside"], json!([wait]));
        }
        running.stop().await.unwrap();
        h.check();
    }
}

const MOVED_BUILD: &str = "20261217-000000-aaaaaa";
const AWAY: &str = "doc.bridge.seat.worker.impl.demo.18";
const HANDOFF: &str = "doc.bridge.handoff.worker.impl.demo.18";
/// The write of a move that has proven its reply, before it ends the wait.
const MARK: &str = "create:doc.bridge.move-way.r1";

/// The seat of the document `name`, which no bridge serves, has the reply to its build.
/// Returns its document and the move of the reply to the held desk.
async fn moves_a_reply_of(h: &H, name: &str) -> (Value, Value) {
    let bridge = h.p.connect(&h.p.identity("bridge"));
    let mut row = json!({"kind":"build","id":ASK,"ref":MOVED_BUILD,"purpose":"iterate",
        "expected":"build","turn":"20261217T000000Z-gone"});
    let mut about = json!({"ask":ASK});
    let mut away = json!({"seat":seat("gone")});
    if name == AWAY {
        away = seeded().remove(1).1;
        row["task"] = json!({"repo":"demo","issue":18});
        about = json!({"repo":"demo","issue":18,"ask":ASK});
        let file = "bridge/doc.bridge.handoff.v1.examples/ok/record.json";
        let text = std::fs::read(contracts().join(file)).unwrap();
        let mut handed: Value = serde_json::from_slice(&text).unwrap();
        handed["role"]["asked"] = json!([ASK]);
        let kept = bridge.doc_create(HANDOFF, handed.clone()).await.unwrap();
        away["handoff"] = json!({"revision":kept.0,"turn":handed["role"]["turn"]});
    }
    away["asks"] = json!([row]);
    bridge.doc_create(name, away.clone()).await.unwrap();
    let built = builder_wrote(&h.p, &away["seat"], ASK, &row, "pass").await;
    let reply = Draft::new("note.build", built)
        .id("built")
        .about(serde_json::from_value(about).unwrap());
    let to: Seat = serde_json::from_value(away["seat"].clone()).unwrap();
    let builder = h.p.connect(&h.p.identity("builder"));
    builder.send_note_to(&to, reply).await.unwrap();
    let mut body = override_of("move", at("built", "none"));
    body["value"] = json!(seat("desk"));
    (away, body)
}

/// `fresh` replaces the build while the move ends its wait: after the proof, or as
/// the last look reads its record. The wait is the new build's now, so it stays.
#[tokio::test(start_paused = true)]
async fn a_build_replaced_while_a_move_ends_its_wait_keeps_the_wait() {
    let build = format!("doc.builder.build.{MOVED_BUILD}");
    let control = "doc.bridge.seat.control.gone";
    for (name, point, read) in [
        (AWAY, MARK, false),
        (AWAY, MARK, true),
        (control, MARK, false),
        (control, MARK, true),
    ] {
        let mut h = H::new(json!([hold_all()])).await;
        let (away, body) = moves_a_reply_of(&h, name).await;
        let running = h.start().await;
        h.state("held", None).await;
        let mut gate = h.p.hub.gate(point);
        let asked = ask(&h, "r1", body);
        gate.reached().await;
        if read {
            // The record as it was goes to the last look.
            let reads = h.p.hub.gate(&format!("get:{build}"));
            gate.open();
            reads.reached().await;
            gate = reads;
        }
        let next = "20261217-030000-bbbbbb";
        replies::copy(&h, "builder", MOVED_BUILD, next, |b| {
            b["status"] = json!("running");
        })
        .await;
        replies::amend(&h, "builder", &build, |b| {
            b["replaced"] = json!({"by":next,"override":"override-1"})
        })
        .await;
        gate.open();
        let reply = answer(&h, asked).await;
        assert_eq!(reply["state"], "done", "{reply}");
        assert_eq!(h.doc(name).await, away, "{point} {read}");
        let said = self::record(&h, "r1").await;
        assert!(said.get("set_aside").is_none(), "{said}");
        running.stop().await.unwrap();
        h.check();
    }
}

/// The last look fails again and again after a good proof. The hub keeps few revisions
/// of a document, and no try writes over the handoff that the seat names.
#[tokio::test(start_paused = true)]
async fn a_move_that_is_tried_again_writes_no_handoff() {
    let build = format!("doc.builder.build.{MOVED_BUILD}");
    let mut h = H::new(json!([hold_all()])).await;
    let (_, body) = moves_a_reply_of(&h, AWAY).await;
    let running = h.start().await;
    h.state("held", None).await;
    // The revisions of the handoff since the one that the seat names.
    let since = async |h: &H| {
        let named = h.doc(AWAY).await["handoff"]["revision"].as_u64().unwrap();
        let writes = h.p.hub.writes();
        let of = writes.iter().filter(|w| w.name == HANDOFF);
        of.filter(|w| w.revision.0 > named).count()
    };
    let mut mark = h.p.hub.gate(MARK);
    let mut asked = ask(&h, "r1", body);
    for _ in 0..7 {
        loop {
            tokio::select! {
                biased;
                () = mark.reached() => break,
                reply = &mut asked => panic!("{reply:?}"),
                () = beat(&h) => {}
            }
        }
        let was = json!({"by":"20261217-030000-bbbbbb","override":"override-1"});
        replies::amend(&h, "builder", &build, |b| b["replaced"] = was).await;
        let reads = h.p.hub.gate(&format!("get:{build}"));
        mark.open();
        reads.reached().await;
        replies::amend(&h, "builder", &build, |b| {
            b.as_object_mut().unwrap().remove("replaced");
        })
        .await;
        assert_eq!(since(&h).await, 0);
        mark = h.p.hub.gate(MARK);
        reads.open();
    }
    mark.open();
    let reply = answer(&h, asked).await;
    assert_eq!(reply["state"], "done", "{reply}");
    let doc = h.doc(AWAY).await;
    assert_eq!(doc["asks"], json!([]));
    assert_eq!(since(&h).await, 0);
    running.stop().await.unwrap();
    h.check();
}

/// The other seat has its turn for the moved reply, or the operator dropped it there,
/// and the first seat's hold ends before its next beat: the wait that the reply
/// answers is over there too.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_moved_reply_with_an_end_ends_its_wait_at_the_seat_whose_hold_ends() {
    let task = || Some(json!({"repo":"demo","issue":12}));
    for (task, end) in [
        (None, "turn"),
        (task(), "turn"),
        (None, "drop"),
        (task(), "drop"),
    ] {
        let mut h = H::new(json!([])).await;
        let held = match end {
            "turn" => hold_of(json!(seat("desk"))),
            _ => hold_all(),
        };
        h.change(with_deputy(json!([held]))).await;
        // Of the seat's own document, as one from before its topics is.
        let mut row = json!({"kind":"build","id":ASK,"ref":"20261217-000000-aaaaaa",
            "purpose":"iterate","expected":"build","turn":"20261217T000000Z-gone"});
        let mut about = json!({"ask":ASK});
        if let Some(task) = &task {
            row["task"] = task.clone();
            about = json!({"repo":"demo","issue":12,"ask":ASK});
        }
        let bridge = h.p.connect(&h.p.identity("bridge"));
        let desk = json!({"seat":seat("desk"),"asks":[row]});
        bridge.doc_create(SEAT, desk).await.unwrap();
        let built = builder_wrote(&h.p, &json!(seat("desk")), ASK, &row, "pass").await;
        let running = h.start().await;
        h.state("held", None).await;
        let reply = Draft::new("note.build", built)
            .id("built")
            .about(serde_json::from_value(about).unwrap());
        let builder = h.p.connect(&h.p.identity("builder"));
        let place = builder
            .send_note_to(&seat("desk"), reply)
            .await
            .unwrap()
            .place;
        h.state("held", Some(1)).await;
        let mut body = override_of("move", at("built", "none"));
        body["value"] = json!(seat("deputy"));
        let asked = ask(&h, "r1", body);
        let note = note_doc("built");
        if end == "drop" {
            wrote_doc(&h, &note, |d| d["moves"][0]["request"] == "r1").await;
            let now = bridge.doc_get(&note).await.unwrap().unwrap().revision.0;
            let dropped = ask(&h, "r2", override_of("drop", at("built", now)));
            let reply = dropped.await.unwrap();
            assert_eq!(reply["state"], "done", "{reply}");
        }
        wrote_doc(&h, &note, |d| d["end"]["kind"] == end).await;
        // No beat has come since the move.
        h.change(with_deputy(json!([]))).await;
        h.state("waiting", None).await;
        beat(&h).await;
        h.ack(&place).await;
        beat(&h).await;
        assert_eq!(h.record().await["asks"], json!([]), "{task:?} {end}");
        let reply = answer(&h, asked).await;
        assert_eq!(reply["state"], "done", "{reply}");
        // What waited behind it goes on.
        let next = h.send("next").await;
        h.ack(&next).await;
        running.stop().await.unwrap();
        h.check();
    }
}

/// The move refused the `deliver`. The seat was busy and had read it, and the
/// note came back before its next beat: it waits for the hold as any other.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_deliver_that_a_move_refused_passes_no_hold_when_the_note_is_back() {
    let topic = || Seat::Topic {
        name: "desk".into(),
        repo: "demo".into(),
        issue: 12,
    };
    for (to, about) in [
        (worker("impl"), demo()),
        (topic(), demo()),
        (seat("desk"), Default::default()),
    ] {
        let mut w = W::new().await;
        let mut rules = worker_rules();
        rules["seat"] = with_deputy(json!([]))["seat"].clone();
        w.h.change(rules.clone()).await;
        w.roles.answers(quiet());
        w.roles.hold(1);
        let running = w.start().await;
        w.bind("impl", 1).await;
        note_about(&w.h, &to, "first", about.clone()).await;
        w.h.p
            .hub
            .until(|hub| !messages(hub, "evt.bridge.turn").is_empty())
            .await;
        rules["dispatch_hold"] = json!({"holds":[hold_all()]});
        w.h.change(rules.clone()).await;
        let place = note_about(&w.h, &to, "one", about).await;
        let taken = |hub: &MemoryHub| {
            let notes = messages(hub, "evt.bridge.note");
            notes.iter().any(|m| m.body["note"] == "one")
        };
        w.h.p.hub.until(taken).await;
        let deliver = ask(&w.h, "r1", override_of("deliver", at("one", "none")));
        let doc = note_doc("one");
        wrote_doc(&w.h, &doc, |d| d["overrides"][0]["way"] == "deliver").await;
        w.beats(2).await;
        // Both moves come between two beats.
        for (id, seat) in [("r2", seat("deputy")), ("r3", to.clone())] {
            let hub = w.h.p.connect(&w.h.p.identity("bridge"));
            let now = hub.doc_get(&doc).await.unwrap().unwrap().revision.0;
            let mut body = override_of("move", at("one", now));
            body["value"] = json!(seat);
            if matches!(seat, Seat::Topic { .. }) {
                body["value"] = json!(self::seat("desk"));
            }
            let reply = ask(&w.h, id, body).await.unwrap();
            assert_eq!(reply["state"], "done", "{reply}");
        }
        let turn = w.turns("started")[0].body["id"].clone();
        w.end_turn(&turn).await;
        w.h.p
            .hub
            .until(|hub| {
                let turns = messages(hub, "evt.bridge.turn");
                turns.iter().any(|t| t.body["phase"] != "started")
            })
            .await;
        w.beats(2).await;
        assert_eq!(notes_of(&w.roles.runs()), ["first"], "{to:?}");
        assert!(w.h.doc(&doc).await.get("end").is_none());
        let reply = answer(&w.h, deliver).await;
        assert_eq!(reply["state"], "refused", "{reply}");
        // It goes on with the others, once.
        rules["dispatch_hold"] = json!({"holds":[]});
        w.h.change(rules).await;
        w.h.ack(&place).await;
        // The end of a cut turn has a run alone, which has no note.
        let mut ran = notes_of(&w.roles.runs());
        ran.retain(|id| !id.is_null());
        assert_eq!(ran, ["first", "one"], "{to:?}");
        running.stop().await.unwrap();
        w.check();
    }
}

/// Another note's drop under this note's key says nothing of this note.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn another_notes_drop_ends_no_note() {
    let h = H::new(json!([])).await;
    let other = json!({"note":"other","seat":seat("desk"),
        "end":{"kind":"drop","request":"r9","at":"20261219T120000Z"},
        "overrides":[{"request":"r9","way":"drop","outcome":"done"}]});
    let hub = h.p.connect(&h.p.identity("bridge"));
    let revision = hub.doc_create(&note_doc("one"), other).await.unwrap();
    let running = await_way("bridge startup", h.start()).await;
    let place = h.send("one").await;
    let next = h.send("next").await;
    await_way("next note acknowledgement", h.ack(&next)).await;
    await_way("control seat lease write", beat(&h)).await;
    await_way("control seat lease write", beat(&h)).await;
    assert!(!h.p.hub.events(&place).contains(&Ev::Ack));
    let row = await_way("operator listing", listed(&h)).await;
    assert!(
        row.contains(&format!("one --at {}", revision.0)) && row.contains("cannot be read"),
        "{row}"
    );
    await_way(
        "drop override",
        done(&h, "r1", override_of("drop", at("one", revision.0))),
    )
    .await;
    await_way("control seat lease write", beat(&h)).await;
    await_way("dropped note acknowledgement", h.ack(&place)).await;
    assert_eq!(h.roles.runs().len(), 1);
    await_way("bridge shutdown", running.stop()).await.unwrap();
}

/// What the operator read is not what is there, or the note is not one to move.
#[tokio::test(start_paused = true)]
async fn a_way_acts_on_the_note_as_it_was_read_and_on_no_other() {
    let mut h = H::new(json!([hold()])).await;
    let running = h.start().await;
    h.send("step").await;
    h.state("held", Some(1)).await;
    let to = json!(seat("deputy"));
    let mut step = override_of("move", at("step", "none"));
    step["value"] = to.clone();
    let mut unknown = override_of("move", at("gone", "none"));
    unknown["value"] = to;
    // Another seat would only let a wake go.
    let hub = h.p.connect("notifier");
    let note = Draft::new("note.wake", wake()).id("wake");
    hub.send_note("deputy", note).await.unwrap();
    let mut woken = override_of("move", at("wake", "none"));
    woken["value"] = json!(seat("desk"));
    for (i, (body, why)) in [
        (
            override_of("drop", at("gone", "none")),
            "no note gone is on the hub",
        ),
        (unknown, "no note gone is on the hub"),
        (step, "`hgl-ai coordinator override step`"),
        (
            override_of("deliver", at("wake", "none")),
            "which only the deputy takes",
        ),
        (woken, "wakes the deputy, and no other seat takes it"),
        (override_of("deliver", at("step", 9)), "it is now --at none"),
        (
            override_of("ready", json!({"repo":"demo","issue":12,"head":H1})),
            "demo#12 has no implementor",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let said = refused(&h, &format!("r{i}"), body).await;
        assert!(said.contains(why), "{said}");
    }
    let writes = h.p.hub.writes();
    assert!(writes.iter().all(|w| w.name != note_doc("step")));
    running.stop().await.unwrap();
    h.check();
}

/// A designer gave up a wake, and then the rules make the deputy of its seat. The hub still
/// has the note, but no way brings it back or ends it again.
#[tokio::test(start_paused = true)]
async fn no_way_acts_on_a_wake_that_its_seat_gave_up() {
    let mut h = H::new(json!([])).await;
    let running = h.start().await;
    let hub = h.p.connect("notifier");
    let note = Draft::new("note.wake", wake()).id("wake");
    let place = hub.send_note("desk", note).await.unwrap().place;
    h.p.hub
        .until(|hub| hub.events(&place).contains(&Ev::Term))
        .await;
    let mut changed = rules(json!([]));
    changed["seat"] = json!([]);
    changed["deputy"] = json!({"name":"desk","host":PLAYED_HOST,"default":"quick",
        "models":{"quick":{"model":"model-a","accounts":["login"]}}});
    h.change(changed).await;
    h.p.hub
        .until(|hub| {
            let seats = messages(hub, "evt.bridge.seat");
            seats.last().is_some_and(|m| m.body["role"] == "deputy")
        })
        .await;
    let bridge = h.p.connect(&h.p.identity("bridge"));
    let doc = bridge.doc_get(&note_doc("wake")).await.unwrap().unwrap();
    assert!(doc.value["given_up"].is_object());
    for way in ["deliver", "drop"] {
        let body = override_of(way, at("wake", doc.revision.0));
        let said = refused(&h, way, body).await;
        assert!(said.contains("its seat gave it up"), "{said}");
    }
    assert_eq!(h.doc(&note_doc("wake")).await, doc.value);
    let mut ended = h.events("evt.bridge.note");
    ended.retain(|m| m.body["state"] == "ended");
    assert_eq!(ended.len(), 1);
    assert!(h.roles.runs().is_empty());
    running.stop().await.unwrap();
    h.check();
}

/// `hgl-ai tree`, played: the trees that there are, and what it was asked.
#[derive(Clone, Default)]
struct Trees(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

impl Trees {
    fn played(&self, gone: bool) -> hgl_ai_bridge::PlayedTree {
        let asked = self.0.clone();
        std::sync::Arc::new(move |words| {
            asked.lock().unwrap().push(words.join(" "));
            if gone {
                return (1, json!({"error":"no such tree","code":"gone"}));
            }
            (0, json!({"tree":words[1]}))
        })
    }

    fn asked(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

/// A task's place outlived its task, or stands at the wrong branch. Its host's
/// bridge has it put right, once.
#[tokio::test(start_paused = true)]
async fn the_tree_ways_run_tree_on_its_host_once() {
    let mut h = H::new(json!([])).await;
    let trees = Trees::default();
    h.opts.played_tree = Some(trees.played(false));
    let running = h.start().await;
    let place = format!("{PLAYED_HOST}=demo=12");
    let item = json!({"id":place,"host":PLAYED_HOST});
    let changed = done(&h, "r1", override_of("tree-remove", item.clone())).await;
    assert_eq!(changed["after"]["tree"], place);
    let mut branch = override_of("tree-set-branch", item.clone());
    branch["value"] = json!("q12-fix");
    done(&h, "r2", branch.clone()).await;
    let mut words = vec![
        format!("remove {place} --salvage --json"),
        format!("set-branch {place} q12-fix --json"),
    ];
    assert_eq!(trees.asked(), words);
    // A tree that v2 made, by the words that tree takes for one.
    for (key, removal) in [
        ("desk.my.demo-x-12", "remove desk my.demo-x 12 --json"),
        ("r_1.demo-12-review", "remove r_1 demo 12 --review --json"),
    ] {
        let item = json!({"id":format!("{PLAYED_HOST}.{key}"),"host":PLAYED_HOST});
        done(
            &h,
            key.split('.').next().unwrap(),
            override_of("tree-remove", item),
        )
        .await;
        words.push(removal.into());
        assert_eq!(trees.asked(), words);
    }
    // Asked again it is answered from its record.
    done(&h, "r2", branch.clone()).await;
    branch["value"] = json!("--force");
    let why = refused(&h, "r3", branch).await;
    assert!(why.contains("is no branch"), "{why}");
    for (id, tail) in [("r5", ""), ("r6", "=12=gate")] {
        let item = json!({"id":format!("{PLAYED_HOST}=demo{tail}"),"host":PLAYED_HOST});
        let mut body = override_of("tree-set-branch", item);
        body["value"] = json!("q12-fix");
        let why = refused(&h, id, body).await;
        assert!(why.contains("has no branch to set"), "{why}");
    }
    let elsewhere = json!({"id":"second=demo=12","host":"second"});
    let why = refused(&h, "r4", override_of("tree-remove", elsewhere)).await;
    assert!(why.contains("the tree is on second"), "{why}");
    running.stop().await.unwrap();
    assert_eq!(trees.asked(), words);
    h.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_tree_is_removed_only_after_the_turn_in_it() {
    let mut w = W::new().await;
    let trees = Trees::default();
    w.h.opts.played_tree = Some(trees.played(false));
    w.roles.answers(quiet());
    w.roles.hold(1);
    let running = await_way("bridge startup", w.start()).await;
    await_way("worker binding", w.bind("impl", 1)).await;
    let place = w.assign("first").await;
    let turn = await_way(
        "worker turn to start",
        w.until(DOC, |d| d["turn"]["id"].is_string()),
    )
    .await["turn"]["id"]
        .clone();
    let tree = format!("{PLAYED_HOST}=demo=12");
    let body = override_of("tree-remove", json!({"id":tree,"host":PLAYED_HOST}));
    let why = await_way("tree removal refusal", refused(&w.h, "r1", body.clone())).await;
    let end = format!("`hgl-ai bridge end turn {} ", turn.as_str().unwrap());
    assert!(why.contains(&end), "{why}");
    assert!(trees.asked().is_empty());
    await_way("end-turn reply", w.end_turn(&turn)).await;
    await_way("assignment acknowledgement", w.h.ack(&place)).await;
    await_way(
        "worker turn to clear",
        w.until(DOC, |d| d.get("turn").is_none()),
    )
    .await;
    await_way("tree removal after the turn", done(&w.h, "r2", body)).await;
    assert_eq!(trees.asked(), [format!("remove {tree} --salvage --json")]);
    await_way("bridge shutdown", running.stop()).await.unwrap();
    w.check();
}

/// The command found the tree gone: refused, unless an earlier try of this
/// request can be what removed it.
#[tokio::test(start_paused = true)]
async fn a_tree_that_is_gone_is_done_only_for_a_request_that_was_cut_short() {
    let mut h = H::new(json!([])).await;
    h.opts.played_tree = Some(Trees::default().played(true));
    let place = format!("{PLAYED_HOST}=demo=12");
    let item = json!({"id":place,"host":PLAYED_HOST});
    let mark = json!({"way":"tree-remove","tree":place});
    let bridge = h.p.connect(&h.p.identity("bridge"));
    let cut = "doc.bridge.tree-way.cut";
    bridge.doc_create(cut, mark).await.unwrap();
    let running = h.start().await;
    let why = refused(&h, "new", override_of("tree-remove", item.clone())).await;
    assert_eq!(why, "no such tree");
    done(&h, "cut", override_of("tree-remove", item)).await;
    running.stop().await.unwrap();
}

/// The hub lost the end of a turn that wrote, and the lander's chain of the
/// task's writers breaks there. The seat's document still has it.
#[tokio::test(start_paused = true)]
async fn turns_publishes_the_ends_of_the_writing_turns_again() {
    let h = H::new(json!([])).await;
    let bridge = h.p.connect(&h.p.identity("bridge"));
    let end = example("evt.bridge.turn.v2.examples/ok/ended.json");
    let mut read = end.clone();
    read["can_write"] = json!(false);
    // The end of another task's turn, which is no link of this one's chain.
    let mut other = end.clone();
    other["task"]["issue"] = json!(13);
    other["seat"]["issue"] = json!(13);
    let row =
        |id: &str, body: &Value| json!({"id":id,"body":body,"model_ran":true,"published":true});
    let doc = json!({"seat":worker("impl"),"repo":"demo","issue":12,
        "bindings":[{"number":1,"host":"host-a","account":"claude-a","model":"claude-opus-5-5",
            "level":"task-only","proven":true,"step":"seeded"}],
        "turns":[row("evt-read", &read), row("evt-lost", &end), row("evt-other", &other)]});
    bridge.doc_create(DOC, doc).await.unwrap();
    let running = h.start().await;
    let task = |issue: u64| json!({"repo":"demo","issue":issue});
    let changed = done(&h, "r1", override_of("turns", task(12))).await;
    assert_eq!(changed["after"]["published"], json!(["evt-lost"]));
    let left_out = json!([format!("evt-other of {DOC}")]);
    assert_eq!(changed["after"]["left_out"], left_out);
    let found = h.events("evt.bridge.turn");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].env.id, "evt-lost");
    assert_eq!(found[0].body, end);
    let why = refused(&h, "r2", override_of("turns", task(13))).await;
    assert!(why.contains("demo#13"), "{why}");
    running.stop().await.unwrap();
}

/// A hold of `scope` alone.
/// State's row of pull request 44, which is of demo#12.
async fn pull(h: &H, head: &str) {
    let state = h.p.connect(&h.p.identity("state"));
    let row = json!({"repo":"demo","number":44,"head":head,"task":{"repo":"demo","issue":12},
        "folded":{"place":1,"id":"pr-44"}});
    state.doc_create("doc.state.pr.demo.44", row).await.unwrap();
}

fn ready_at(head: &str, pr: Option<u64>) -> Value {
    let mut item = json!({"repo":"demo","issue":12,"head":head});
    if let Some(pr) = pr {
        item["pr"] = json!(pr);
    }
    override_of("ready", item)
}

/// Ask for a `ready` at H1, and wait until the turn that it starts has ended. The turn is a
/// real process: beats that go on meanwhile can use up the hour that the request waits.
#[cfg(feature = "integration")]
async fn ready_ran(w: &W, id: &str) -> Value {
    let asked = ask(&w.h, id, ready_at(H1, Some(44)));
    let decided = |doc: &Value| {
        let mut rows = doc["overrides"].as_array().into_iter().flatten();
        rows.any(|row| row["request"] == id && row["outcome"].is_string())
    };
    w.until(DOC, decided).await;
    answer(&w.h, asked).await
}

/// The document of the task's implementor, bound to `host`.
async fn implementor(h: &H, host: &str, asks: Value) {
    let doc = json!({"seat":worker("impl"),"repo":"demo","issue":12,"asks":asks,
        "bindings":[{"number":1,"host":host,"account":"login","model":"model-a",
            "level":"task-only","proven":true,"step":"seeded"}]});
    let bridge = h.p.connect(&h.p.identity("bridge"));
    bridge.doc_create(DOC, doc).await.unwrap();
}

/// The work is pushed, and no release test passes, so no Ready goes out. The operator's
/// `ready` starts a turn of the implementor that says so, though its seat is held.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn ready_publishes_the_ready_that_a_test_holds_back_under_a_hold() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    let place = w.assign("first").await;
    w.h.ack(&place).await;
    pull(&w.h, H1).await;
    w.h.change(held_workers()).await;
    w.h.state("held", None).await;
    // The first try finds the tree elsewhere, and its reason is the refusal.
    w.roles.answer(2, failed(quiet()));
    let reply = ready_ran(&w, "r1").await;
    assert_eq!(reply["state"], "refused", "{reply}");
    let why = reply["reason"].as_str().unwrap();
    assert!(why.contains("made no Ready: push refused"), "{why}");
    assert!(w.h.events("evt.roles.ready").is_empty());

    let about = json!({"repo":"demo","issue":12,"head":H1});
    let body = json!({"text":"[codex] Ready: demo#44\n","branch":"q12","override":"r2"});
    // Roles names no pull request that no note named to it: the bridge does.
    let ready = json!({"kind":"evt.roles.ready","about":about,"body":body});
    w.roles
        .answer(3, json!({"outcome":"clean","messages":[ready]}));
    let reply = ready_ran(&w, "r2").await;
    assert_eq!(reply["state"], "done", "{reply}");
    let changed = record(&w.h, "r2").await;
    let sent = w.h.events("evt.roles.ready");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].body, body);
    assert_eq!(sent[0].env.about.as_ref().unwrap().pr, Some(44));
    assert_eq!(
        sent[0].env.about.as_ref().unwrap().head.as_deref(),
        Some(H1)
    );
    assert_eq!(sent[0].env.from_seat(), Some(worker("impl")));
    assert_eq!(changed["after"]["ready"], sent[0].env.id);
    let set_aside = format!("the release tests of demo#12 at {H1}");
    assert_eq!(changed["set_aside"], json!([set_aside]));

    let runs = w.roles.runs();
    assert_eq!(runs.len(), 3);
    assert!(runs[2].get("notes").is_none());
    let asked = json!({"request":"r2","way":"ready","repo":"demo","issue":12,"head":H1});
    assert_eq!(runs[2]["override"], asked);
    let turns = w.h.events("evt.bridge.turn").into_iter();
    let turns: Vec<_> = turns.filter(|t| t.body["override"] == "r2").collect();
    let phases: Vec<_> = turns.iter().map(|t| &t.body["phase"]).collect();
    assert_eq!(phases, ["started", "ended"]);
    // Asked again it is answered from its record.
    done(&w.h, "r2", ready_at(H1, Some(44))).await;
    assert_eq!(w.h.events("evt.roles.ready").len(), 1);
    running.stop().await.unwrap();
    w.check();
}

/// The operator read another pull request or head than the task has now, or nothing can
/// start the turn. Each refusal says what to do.
#[tokio::test(start_paused = true)]
async fn ready_is_refused_for_another_pull_request_or_head_and_where_no_turn_can_start() {
    let mut h = H::new(json!([])).await;
    let running = h.start().await;
    let why = refused(&h, "r1", ready_at(H1, None)).await;
    assert!(why.contains("no implementor with a binding"), "{why}");
    pull(&h, H1).await;
    implementor(&h, "host-a", json!([build(ASK)])).await;
    let wait = format!("`hgl-ai bridge end wait worker.impl.demo.12 {ASK} --reason REASON`");
    for (id, body, says) in [
        ("r2", ready_at(H1, None), "name it with --pr 44"),
        ("r3", ready_at(H1, Some(45)), "45 is no open pull request"),
        ("r4", ready_at(H2, Some(44)), "is at 1111"),
        ("r5", ready_at(H1, Some(44)), wait.as_str()),
    ] {
        let why = refused(&h, id, body).await;
        assert!(why.contains(says), "{why}");
    }
    assert!(!ever(&h, DOC, |d| d.get("overrides").is_some()));
    running.stop().await.unwrap();
    h.check();
}

/// The implementor's document cannot be read, so nothing is written on it.
#[tokio::test(start_paused = true)]
async fn ready_is_refused_where_the_implementors_document_cannot_be_read() {
    let h = H::new(json!([])).await;
    implementor(&h, "host-a", json!([{"id":"q-0123abcd"}])).await;
    let running = h.start().await;
    let why = refused(&h, "r1", ready_at(H1, None)).await;
    assert!(why.contains("cannot be read"), "{why}");
    assert!(why.contains("`seat-documents`"), "{why}");
    assert!(!ever(&h, DOC, |d| d.get("overrides").is_some()));
    running.stop().await.unwrap();
}

/// The task's closure waits under the hold. A `ready` that comes after it is refused, and
/// opens the hold for neither.
#[tokio::test(start_paused = true)]
async fn a_ready_after_the_closure_of_its_task_is_refused_under_a_hold() {
    let mut h = H::new(json!([hold_all()])).await;
    implementor(&h, PLAYED_HOST, json!([])).await;
    let running = h.start().await;
    let closed = Draft::new("note.closed", json!({}))
        .id("closed")
        .about(demo());
    let hub = h.p.connect("coordinator");
    hub.send_note_to(&worker("impl"), closed).await.unwrap();
    let taken = |hub: &MemoryHub| !messages(hub, "evt.bridge.note").is_empty();
    h.p.hub.until(taken).await;
    let why = refused(&h, "r1", ready_at(H1, None)).await;
    assert!(why.contains("the task is over"), "{why}");
    assert_eq!(h.doc(DOC).await["overrides"][0]["outcome"], "refused");
    assert!(h.roles.runs().is_empty());
    assert!(h.events("evt.bridge.turn").is_empty());
    running.stop().await.unwrap();
    h.check();
}

/// After its answer to a restart hold the implementor's bridge starts no turn in this
/// boot, for a `ready` neither.
#[tokio::test(start_paused = true)]
async fn a_stopped_bridge_refuses_a_ready() {
    let mut h = H::new(json!([restart()])).await;
    implementor(&h, PLAYED_HOST, json!([])).await;
    let running = h.start().await;
    h.state("stopped", None).await;
    let why = refused(&h, "r1", ready_at(H1, None)).await;
    assert!(why.contains("restart it, then ask anew"), "{why}");
    assert!(h.roles.runs().is_empty());
    assert!(h.events("evt.bridge.turn").is_empty());
    running.stop().await.unwrap();
    h.check();
}

fn hold_of(scope: Value) -> Value {
    json!({"id":7,"by":"operator","reason":"maintenance","at":"20261219T120000Z",
        "covers":{"kind":"seat","seat":scope}})
}

/// Whether a write of the document has what `is` takes.
fn ever(h: &H, name: &str, is: impl Fn(&Value) -> bool) -> bool {
    let writes = h.p.hub.writes();
    writes.iter().any(|w| w.name == name && is(&w.value))
}

/// The bridge of the first seat was away while the note was moved and its turn began.
#[tokio::test(start_paused = true)]
async fn a_moved_note_with_a_turn_is_settled_at_the_seat_that_was_away() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    let bridge = w.h.p.connect(&w.h.p.identity("bridge"));
    let moves = json!([{"from":worker("impl"),"to":worker("debug"),"request":"r1"}]);
    let ran = json!({"note":"one","seat":worker("debug"),"moves":moves,
        "end":{"kind":"turn","turn":"20261219T120000Z-second-debug-demo-12-1"}});
    bridge.doc_create(&note_doc("one"), ran).await.unwrap();
    let place = w.assign("one").await;
    w.h.ack(&place).await;
    assert!(w.roles.runs().is_empty());
    running.stop().await.unwrap();
    w.check();
}

/// A restart gives the note again that the operator dropped. It answers nothing.
#[tokio::test(start_paused = true)]
async fn a_dropped_reply_that_is_given_again_ends_no_wait() {
    let mut h = H::new(json!([])).await;
    let bridge = h.p.connect(&h.p.identity("bridge"));
    let asks = json!([{"kind":"question","id":"q-0123abcd","task":{"repo":"demo","issue":12}}]);
    let desk = json!({"seat":seat("desk"),"asks":asks});
    bridge.doc_create(SEAT, desk).await.unwrap();
    let dropped = json!({"note":"one","seat":seat("desk"),
        "end":{"kind":"drop","request":"r1"},
        "overrides":[{"request":"r1","way":"drop","outcome":"done"}]});
    bridge.doc_create(&note_doc("one"), dropped).await.unwrap();
    let about = kit::About {
        ask: Some("q-0123abcd".into()),
        ..demo()
    };
    let said = Draft::new("note.answer", json!({"text":"yes"}))
        .id("one")
        .about(about);
    let owner = h.p.connect(&h.p.identity("owner"));
    let place = owner.send_note_to(&seat("desk"), said).await.unwrap().place;
    let running = h.start().await;
    h.ack(&place).await;
    assert_eq!(h.record().await["asks"], asks);
    running.stop().await.unwrap();
    h.check();
}

/// The operator drops the closure that a hold kept, and clears the hold before the
/// seat's next beat, or drops it while the seat takes it. The task is not over.
#[tokio::test(start_paused = true)]
async fn a_dropped_closure_ends_no_topic_and_no_wait() {
    for raced in [false, true] {
        let mut h = H::new(json!([hold()])).await;
        let bridge = h.p.connect(&h.p.identity("bridge"));
        let asks = json!([{"kind":"question","id":"q-0123abcd","task":{"repo":"demo","issue":12}}]);
        let desk = json!({"seat":seat("desk"),"asks":asks});
        bridge.doc_create(SEAT, desk).await.unwrap();
        let running = h.start().await;
        let closed = Draft::new("note.closed", json!({"text":"Closed"}))
            .id("closed")
            .about(demo());
        let coordinator = h.p.connect("coordinator");
        let place = coordinator.send_note("desk", closed).await.unwrap().place;
        h.state("held", Some(1)).await;
        let opens = raced.then(|| h.p.hub.gate(&format!("create:{TOPIC}")));
        if let Some(opens) = &opens {
            h.change(rules(json!([]))).await;
            opens.reached().await;
        }
        let body = override_of("drop", at("closed", "none"));
        let reply = ask(&h, "r1", body).await.unwrap();
        assert_eq!(reply["state"], "done", "{reply}");
        match &opens {
            Some(opens) => opens.open(),
            None => h.change(rules(json!([]))).await,
        }
        h.ack(&place).await;
        assert_eq!(h.record().await["asks"], asks, "raced: {raced}");
        assert!(!ever(&h, TOPIC, |d| !raced || d.get("ended").is_some()));
        running.stop().await.unwrap();
        h.check();
    }
}

/// The drop comes once the seat's asks are gone and before the topic's end is written,
/// and again after the seat retired with the topic ended and the note not.
#[tokio::test(start_paused = true)]
async fn a_closure_whose_close_has_begun_is_not_dropped() {
    let mut h = H::new(json!([])).await;
    let bridge = h.p.connect(&h.p.identity("bridge"));
    let asks = json!([{"kind":"question","id":"q-0123abcd","task":{"repo":"demo","issue":12}}]);
    let desk = json!({"seat":seat("desk"),"asks":asks});
    bridge.doc_create(SEAT, desk).await.unwrap();
    let ends = h.p.hub.gate(&format!("put:{TOPIC}"));
    let running = h.start().await;
    let closed = Draft::new("note.closed", json!({"text":"Closed"}))
        .id("closed")
        .about(demo());
    let coordinator = h.p.connect("coordinator");
    let place = coordinator.send_note("desk", closed).await.unwrap().place;
    ends.reached().await;
    let own = h.record().await;
    assert!(own["asks"].as_array().is_none_or(Vec::is_empty), "{own}");
    let key = note_doc("closed");
    let now = bridge.doc_get(&key).await.unwrap().unwrap().revision.0;
    // As the operator read it before the close began, and as it is now.
    for (id, read) in [("r1", json!("none")), ("r2", json!(now))] {
        let reply = ask(&h, id, override_of("drop", at("closed", read)));
        let reply = reply.await.unwrap();
        assert_eq!(reply["state"], "refused", "{reply}");
        let why = reply["reason"].as_str().unwrap();
        assert!(why.contains("has begun"), "{why}");
    }
    // The rules lose the seat in the same pass, so it takes the note no further.
    let mut without = rules(json!([]));
    without["seat"] = json!([]);
    h.change(without).await;
    ends.open();
    let retired = |hub: &MemoryHub| {
        let writes = hub.writes();
        let last = writes.iter().rfind(|w| w.name == SEAT);
        last.is_some_and(|w| w.value.get("serving").is_none())
    };
    h.p.hub.until(retired).await;
    assert!(ever(&h, TOPIC, |d| d.get("ended").is_some()));
    let left = bridge.doc_get(&key).await.unwrap().unwrap();
    assert!(left.value.get("end").is_none(), "{}", left.value);
    assert_eq!(left.revision.0, now);
    let reply = ask(&h, "r3", override_of("drop", at("closed", now)));
    let reply = reply.await.unwrap();
    assert_eq!(reply["state"], "refused", "{reply}");
    // The bridge that serves the seat next ends the note.
    h.change(rules(json!([]))).await;
    h.ack(&place).await;
    let end = h.doc(&key).await["end"].clone();
    assert!(end["cleared"].is_object(), "{end}");
    running.stop().await.unwrap();
    h.check();
}

/// The same for a close that has a last turn.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_closure_is_not_dropped_while_its_last_turn_is_admitted() {
    let mut w = W::new().await;
    let mut config = worker_rules();
    config["context"] = json!({"distil":["designer"]});
    w.h.change(config).await;
    w.roles.answers(json!({"outcome":"clean","messages":[],
        "run":{"session":"model-a-[desk-demo#12]","result_ok":true}}));
    let running = w.start().await;
    let open = w.h.send_task("open").await;
    w.h.ack(&open).await;
    // The claim creates the document. The turn's admission is its first update.
    let key = note_doc("closed");
    let admits = w.h.p.hub.gate(&format!("put:{key}"));
    let closed = Draft::new("note.closed", json!({"text":"Closed"}))
        .id("closed")
        .about(demo());
    let coordinator = w.h.p.connect("coordinator");
    let place = coordinator.send_note("desk", closed).await.unwrap().place;
    admits.reached().await;
    let bridge = w.h.p.connect(&w.h.p.identity("bridge"));
    let now = bridge.doc_get(&key).await.unwrap().unwrap().revision.0;
    let reply = ask(&w.h, "r1", override_of("drop", at("closed", now)));
    let reply = reply.await.unwrap();
    assert_eq!(reply["state"], "refused", "{reply}");
    admits.open();
    w.h.ack(&place).await;
    w.until(TOPIC, |d| d.get("cleared_by").is_some()).await;
    assert_eq!(w.h.doc(&key).await["end"]["kind"], "turn");
    assert_eq!(w.roles.runs().len(), 2);
    running.stop().await.unwrap();
    w.check();
}

/// The notice of the move goes out under the request's id, so the hub has to have no
/// other message by it. Nothing is moved where it has.
#[tokio::test(start_paused = true)]
async fn a_move_whose_id_is_another_messages_moves_nothing() {
    let mut h = H::new(json!([])).await;
    h.change(with_deputy(json!([hold_all()]))).await;
    let running = h.start().await;
    note(&h, &seat("desk"), "one").await;
    // The notice of another note's move, and one of this note to another seat.
    let bridge = h.p.connect(&h.p.identity("bridge"));
    for (id, of, to) in [("r1", "two", "deputy"), ("r2", "one", "desk")] {
        let of = kit::About {
            note: Some(of.into()),
            ..demo()
        };
        let notice = Draft::new("note.moved", Value::Null).id(id).about(of);
        bridge.send_note_to(&seat(to), notice).await.unwrap();
    }
    let mut body = override_of("move", at("one", "none"));
    body["value"] = json!(seat("deputy"));
    for id in ["one", "r1", "r2"] {
        let why = refused(&h, id, body.clone()).await;
        assert!(why.contains("another message's"), "{why}");
    }
    assert!(!ever(&h, &note_doc("one"), |_| true));
    done(&h, "r3", body).await;
    running.stop().await.unwrap();
    h.check();
}

/// The record has the document that the operator read, with a `deliver` that waited.
#[tokio::test(start_paused = true)]
async fn a_record_has_the_document_as_it_was_before_the_way() {
    for way in ["drop", "move"] {
        let mut h = H::new(json!([])).await;
        h.change(with_deputy(json!([hold_all()]))).await;
        let running = h.start().await;
        note(&h, &seat("desk"), "one").await;
        h.state("held", Some(1)).await;
        let deliver = ask(&h, "r1", override_of("deliver", at("one", "none")));
        let key = note_doc("one");
        wrote_doc(&h, &key, |d| d["overrides"][0]["way"] == "deliver").await;
        let bridge = h.p.connect(&h.p.identity("bridge"));
        let was = bridge.doc_get(&key).await.unwrap().unwrap();
        assert!(was.value["overrides"][0].get("outcome").is_none());
        let mut body = override_of(way, at("one", was.revision.0));
        if way == "move" {
            body["value"] = json!(seat("deputy"));
        }
        let reply = ask(&h, "r2", body).await.unwrap();
        assert_eq!(reply["state"], "done", "{reply}");
        let record = record(&h, "r2").await;
        assert_eq!(record["before"], was.value, "{way}");
        assert_eq!(record["after"]["overrides"][0]["outcome"], "refused");
        assert_eq!(answer(&h, deliver).await["state"], "refused");
        running.stop().await.unwrap();
        h.check();
    }
}

/// The seat alone is held, and not its topic by name. The note is moved away and back
/// after the pass read its `deliver`, which the first move refused.
#[tokio::test(start_paused = true)]
async fn a_topics_note_moved_in_the_pass_that_takes_it_stays_under_the_seats_hold() {
    let mut h = H::new(json!([])).await;
    let held = hold_of(json!(seat("desk")));
    h.change(with_deputy(json!([held]))).await;
    let running = h.start().await;
    note(&h, &seat("desk"), "one").await;
    h.state("held", Some(1)).await;
    let deliver = ask(&h, "r1", override_of("deliver", at("one", "none")));
    let doc = note_doc("one");
    wrote_doc(&h, &doc, |d| d["overrides"][0]["way"] == "deliver").await;
    let opens = h.p.hub.gate(&format!("create:{TOPIC}"));
    beat(&h).await;
    opens.reached().await;
    let bridge = h.p.connect(&h.p.identity("bridge"));
    for (id, to) in [("r2", "deputy"), ("r3", "desk")] {
        let now = bridge.doc_get(&doc).await.unwrap().unwrap().revision.0;
        let mut body = override_of("move", at("one", now));
        body["value"] = json!(seat(to));
        let reply = ask(&h, id, body).await.unwrap();
        assert_eq!(reply["state"], "done", "{reply}");
    }
    opens.open();
    assert_eq!(answer(&h, deliver).await["state"], "refused");
    beat(&h).await;
    beat(&h).await;
    assert!(!ever(&h, &doc, |d| d.get("end").is_some()));
    assert!(h.roles.runs().is_empty());
    running.stop().await.unwrap();
    h.check();
}

/// A hold of one topic keeps its notes back, and health says so.
#[tokio::test(start_paused = true)]
async fn health_lists_a_note_that_a_hold_of_its_topic_keeps() {
    let mut h = H::new(json!([])).await;
    let topic = json!({"kind":"topic","name":"desk","repo":"demo","issue":12});
    h.change(rules(json!([hold_of(topic)]))).await;
    let running = h.start().await;
    h.send_task("one").await;
    let queued = |hub: &MemoryHub| !messages(hub, "evt.bridge.note").is_empty();
    h.p.hub.until(queued).await;
    beat(&h).await;
    let row = listed(&h).await;
    let why = "topic.desk.demo.12 is held by hold 7 (maintenance): one --at none";
    assert!(row.contains(why), "{row}");
    assert!(h.roles.runs().is_empty());
    running.stop().await.unwrap();
    h.check();
}
