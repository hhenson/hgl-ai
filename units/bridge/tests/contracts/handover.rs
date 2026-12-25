//! Two bridges of one host on one data directory, as in a handover (hgl-ai#4953).
use super::*;
use hgl_ai_kit::hub::memory::Gate;

/// Start a second bridge beside the one that runs. The first one's service is kept busy
/// until the gate opens, so the second one is given each request. Its loop has looked at
/// every seat once this returns.
async fn beside(h: &mut H) -> (Gate, Running) {
    let busy = h.p.hub.gate("get:doc.bridge.seat.control.missing");
    h.p.ask("bridge", "run", cancel("other", "missing"))
        .unwrap();
    busy.reached().await;
    let mut second = h.start().await;
    h.check_loop(&mut second).await;
    (busy, second)
}

/// The lock file of a bridge that ends its last turns.
fn finishing(h: &H) -> std::fs::File {
    let file = std::fs::File::create(h.opts.data_dir.join("bridge.finishing")).unwrap();
    file.try_lock().unwrap();
    file
}

/// A worker's turn that has prepared and waits for a word: its note and its document.
async fn running_turn(w: &W) -> (Place, Value) {
    w.bind("impl", 1).await;
    w.roles.hold(1);
    w.roles.pipes_reply(1);
    let place = w.assign("long").await;
    w.roles.replied(1).await;
    w.h.p
        .hub
        .until(|hub| !messages(hub, "evt.bridge.turn").is_empty())
        .await;
    (place, w.h.doc(DOC).await)
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_second_bridge_only_reads_a_seat_and_passes_the_end_of_its_turn_on() {
    let mut w = W::new().await;
    let first = w.start().await;
    let (place, doc) = running_turn(&w).await;
    let bound = w.seats("bound").len();
    let (busy, mut second) = beside(&mut w.h).await;
    // The beat tries the lock again, and comes before the request that follows it.
    w.beats(1).await;
    w.h.check_loop(&mut second).await;
    assert_eq!(w.h.doc(DOC).await, doc);
    assert_eq!(w.h.events("evt.bridge.turn").len(), 1);
    assert_eq!(w.seats("bound").len(), bound);
    let end = json!({"turn":doc["turn"]["id"],"decision":{"action":"end"},"reason":"stop"});
    let end = w.h.p.ask("bridge", "run", end).unwrap();
    second.wait(|s| s.answered.contains(&end)).await;
    assert_eq!(w.h.p.reply(&end).unwrap().body["state"], "accepted");
    w.h.ack(&place).await;
    assert_eq!(w.roles.runs().len(), 1);
    let turns = w.h.events("evt.bridge.turn");
    assert_eq!(turns.len(), 2);
    assert_ne!(turns[1].body["ending"]["kind"], "restart");
    busy.open();
    second.stop().await.unwrap();
    first.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn the_second_bridge_recovers_the_turn_at_its_beat_once_the_first_is_gone() {
    let mut w = W::new().await;
    let first = w.start().await;
    let (place, doc) = running_turn(&w).await;
    let alone = json!({"outcome":"clean","messages":[],"owed_end":paid(H1, true)});
    w.roles.answer(2, alone);
    let (busy, second) = beside(&mut w.h).await;
    busy.open();
    first.stop().await.unwrap();
    assert_eq!(w.h.doc(DOC).await["turn"]["id"], doc["turn"]["id"]);
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    let ended = w
        .until(DOC, |d| d["turns"][0]["owed"]["done"]["published"] == true)
        .await;
    w.h.ack(&place).await;
    let failed = &ended["turns"][0]["body"];
    assert_eq!(failed["id"], doc["turn"]["id"]);
    assert_eq!(failed["ending"]["kind"], "restart");
    assert_eq!(w.roles.runs()[1]["owed"]["turn"], doc["turn"]["end_id"]);
    second.stop().await.unwrap();
    w.check();
}

#[tokio::test(start_paused = true)]
async fn a_wait_ends_at_the_bridge_that_has_the_seat() {
    let mut h = H::new(json!([])).await;
    let ask = json!({"kind":"build","id":"old","task":{"repo":"demo","issue":12}});
    let desk = json!({"seat":{"kind":"control","name":"desk"},"asks":[ask]});
    let bridge = h.p.connect(&h.p.identity("bridge"));
    bridge.doc_create(SEAT, desk).await.unwrap();
    let first = h.start().await;
    h.state("waiting", None).await;
    let (busy, mut second) = beside(&mut h).await;
    let end = h.p.ask("bridge", "run", cancel("old", "desk")).unwrap();
    second.wait(|s| s.answered.contains(&end)).await;
    assert_eq!(h.p.reply(&end).unwrap().body["state"], "done");
    assert_eq!(h.record().await["asks"], json!([]));
    let slot = format!("doc.bridge.run.{PLAYED_HOST}");
    let asked = |w: &hgl_ai_kit::hub::memory::Write| {
        w.name == slot && w.value["request"]["env"]["id"] == end.as_str()
    };
    assert!(h.p.hub.writes().iter().any(asked));
    busy.open();
    second.stop().await.unwrap();
    first.stop().await.unwrap();
    h.check();
}

#[tokio::test(start_paused = true)]
async fn a_restart_hold_gets_no_stopped_while_a_bridge_is_finishing() {
    let mut h = H::new(json!([restart()])).await;
    let held = finishing(&h);
    let mut running = h.start().await;
    h.state("held", None).await;
    // Each request is a step of the loop, and each step looks at the drain.
    for _ in 0..2 {
        h.check_loop(&mut running).await;
    }
    assert!(h.events("evt.bridge.drain").is_empty());
    drop(held);
    h.check_loop(&mut running).await;
    h.p.hub
        .until(|hub| !messages(hub, "evt.bridge.drain").is_empty())
        .await;
    assert_eq!(h.events("evt.bridge.drain")[0].body["outcome"], "stopped");
    running.stop().await.unwrap();
    h.check();
}

/// Both write the one drain record of their host.
#[tokio::test(start_paused = true)]
async fn two_bridges_answer_a_restart_hold_once() {
    let mut h = H::new(json!([])).await;
    let first = h.start().await;
    h.state("idle", None).await;
    let held = finishing(&h);
    let (busy, mut second) = beside(&mut h).await;
    h.change(rules(json!([restart()]))).await;
    h.state("held", None).await;
    h.check_loop(&mut second).await;
    assert!(h.events("evt.bridge.drain").is_empty());
    h.change(rules(json!([]))).await;
    h.p.hub
        .until(|hub| !messages(hub, "evt.bridge.drain").is_empty())
        .await;
    h.check_loop(&mut second).await;
    let drains = h.events("evt.bridge.drain");
    assert_eq!(drains.len(), 1);
    assert_eq!(drains[0].body["outcome"], "not-stopped");
    drop(held);
    busy.open();
    // A loop that ended would be an error here.
    second.stop().await.unwrap();
    first.stop().await.unwrap();
    h.check();
}
