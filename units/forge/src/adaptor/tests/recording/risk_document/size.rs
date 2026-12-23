//! A result is committed only where it leaves room for the next `refreshing`.
use super::*;

const LIMIT: usize = MAX_DOC_BYTES - (16 << 10);

fn length(value: &Value) -> usize {
    value.to_string().len()
}

// Labels of 200 letters, and one that fills up to `bytes` more in all.
fn filler(bytes: usize) -> Vec<String> {
    let whole = bytes / 211;
    let mut names = (0..whole)
        .map(|i| format!("{i:08}{}", "x".repeat(200)))
        .collect::<Vec<_>>();
    // `"name",` costs three more than the name.
    let rest = bytes - whole * 211;
    names.push("y".repeat(rest.max(4) - 3));
    names
}

/// PR 40 closes 41, whose labels make a result that is `over` past the limit.
async fn sized(over: isize) -> (Rig, hgl_ai_kit::Reply) {
    let mut world = World::new();
    world.edit("closes #41", DATE);
    let rig = Rig::unbound(world).await.restarted().await;
    rig.read().await;
    // The same length of request and place each time, so only the labels differ.
    let reply = rig
        .ask(&rig.request("ask-0", HEAD, json!({"by":"opened"})))
        .await;
    assert_eq!(reply.state, ReplyState::Done);
    let base = length(&rig.doc().await.unwrap().value);
    // The last name has no comma.
    let room = (LIMIT - base + 1).checked_add_signed(over).unwrap();
    rig.world(|w| w.item(41).labels = filler(room));
    let reply = rig
        .ask(&rig.request("ask-1", HEAD, json!({"by":"opened"})))
        .await;
    (rig, reply)
}

#[tokio::test(start_paused = true)]
async fn a_result_at_the_limit_is_committed() {
    let (rig, reply) = sized(0).await;
    assert_eq!(reply.state, ReplyState::Done, "{reply:?}");
    let doc = rig.doc().await.unwrap().value;
    assert_eq!(length(&doc), LIMIT);
    assert_eq!(doc["read"]["complete"], true);
}

#[tokio::test(start_paused = true)]
async fn a_result_one_byte_over_the_limit_is_not_committed_and_the_last_one_stays() {
    let (rig, reply) = sized(1).await;
    assert_eq!(reply.state, ReplyState::Refused);
    let doc = rig.doc().await.unwrap().value;
    valid("doc.forge.risk.v1", &doc);
    assert_eq!(doc["state"], "refreshing");
    assert_eq!(doc["read"]["complete"], true);
    assert_eq!(doc["read"]["refresh"]["asks"], json!(["ask-0"]));
    assert!(rig.ingress.docs.risk.check().line().contains("too large"));
    // It is not repeated for its size.
    let calls = rig.world(|w| w.calls.len());
    rig.clock.advance(chrono::Duration::hours(1));
    rig.idle().await;
    assert_eq!(rig.world(|w| w.calls.len()), calls);
}

#[tokio::test(start_paused = true)]
async fn the_longest_refreshing_fits_beside_the_largest_result() {
    let (rig, _) = sized(0).await;
    let rig = rig.restarted().await;
    rig.idle().await;
    let hold = rig.bus.gate(&format!("put:{DOC}"));
    rig.ingress.docs.risk.read_asked("alpha", 40, "ask-2");
    hold.reached().await;
    let ask = |i: usize| rig.request(&format!("{i:0160}"), HEAD, json!({"by":"opened"}));
    let asks = (0..65).map(ask).collect::<Vec<_>>();
    let largest = async {
        rig.ingress.docs.risk.asked(65).await;
        hold.open();
        let doc = rig.when(|v| {
            let asks = v["refreshing"]["asks"].as_array();
            asks.is_some_and(|a| a.len() == 64)
        });
        length(&doc.await.value)
    };
    let replies = futures::future::join_all(asks.iter().map(|m| rig.ask(m)));
    let (_, largest) = tokio::join!(replies, largest);
    assert!((LIMIT + 1..=MAX_DOC_BYTES).contains(&largest), "{largest}");
    // The next reason begins a new attempt, and what fits is committed.
    rig.world(|w| w.item(41).labels.truncate(1));
    rig.world(|w| w.edit("", "2026-12-18T17:00:01Z"));
    let msg = rig.request("ask-3", HEAD, json!({"by":"opened"}));
    let reply = rig.ask(&msg).await;
    assert_eq!(reply.state, ReplyState::Done);
}

#[tokio::test(start_paused = true)]
async fn a_failure_that_does_not_fit_beside_the_last_complete_result_is_not_committed() {
    let mut world = World::new();
    world.edit("", DATE);
    world.item(40).labels = filler(LIMIT * 6 / 10);
    let rig = Rig::unbound(world).await.restarted().await;
    let whole = rig.read().await;
    assert_eq!(whole["complete"], true);
    rig.world(|w| {
        let row = event(301, false, "x", "never", dev());
        w.item(40).timeline.push(row);
    });
    let mut rig = rig;
    for i in 0..2 {
        let msg = rig.request(&format!("ask-{i}"), HEAD, json!({"by":"opened"}));
        let reply = rig.ask(&msg).await;
        assert_eq!(reply.state, ReplyState::Refused);
        let doc = rig.doc().await.unwrap().value;
        assert_eq!(doc["state"], "refreshing");
        assert_eq!(doc["read"], whole);
        assert!(doc.get("kept").is_none());
        rig = rig.restarted().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_seen_label_that_does_not_fit_is_left_out_and_the_memory_says_so() {
    for spare in [0, 200] {
        let (rig, reply) = sized(-spare).await;
        assert_eq!(reply.state, ReplyState::Done);
        let full = rig.doc().await.unwrap().value;
        assert_eq!(length(&full), LIMIT - spare.unsigned_abs());
        // Too large now, with a label that the document has no result for.
        let label = "z".repeat(spare.unsigned_abs() + 1);
        rig.world(|w| w.item(41).labels.push(label));
        let reply = rig
            .ask(&rig.request("ask-2", HEAD, json!({"by":"opened"})))
            .await;
        assert_eq!(reply.state, ReplyState::Refused);
        let mut doc = rig.doc().await.unwrap().value;
        valid("doc.forge.risk.v1", &doc);
        assert_eq!(doc["read"], full["read"]);
        assert_eq!(doc["seen"]["whole"], false);
        // At most the word that the memory is not whole uses the room.
        doc.as_object_mut().unwrap().remove("refreshing");
        assert!(length(&doc) <= LIMIT + 64);
    }
}

#[tokio::test(start_paused = true)]
async fn a_memory_that_is_not_whole_stays_so() {
    let mut rig = Rig::new().await;
    rig.read().await;
    let mut doc = rig.doc().await.unwrap();
    doc.value["seen"] = json!({"labels":[],"whole":false});
    let hub = rig.bus.connect(ROLE);
    hub.doc_update(DOC, doc.value, doc.revision).await.unwrap();
    for _ in 0..2 {
        rig = rig.restarted().await;
        let doc = rig.current().await;
        assert_eq!(doc["read"]["complete"], true);
        assert_eq!(doc["seen"], json!({"labels":[],"whole":false}));
    }
    rig.world(|w| w.item(41).labels = vec!["risk-high".into()]);
    rig.hook("issues", "label_updated", 41).await;
    assert_eq!(rig.current().await["seen"]["whole"], false);
}
