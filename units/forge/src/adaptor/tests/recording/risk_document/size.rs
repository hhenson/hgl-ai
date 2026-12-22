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

#[tokio::test(start_paused = true)]
async fn a_result_is_committed_at_the_limit_and_not_one_byte_over_it() {
    let mut world = World::new();
    world.edit("closes #41", DATE);
    let rig = Rig::unbound(world).await.restarted().await;
    rig.read().await;
    let opened = || json!({"by":"opened"});
    // The same length of request and place each time, so only the labels differ.
    let reply = rig.ask(&rig.request("ask-0", HEAD, opened())).await;
    assert_eq!(reply.state, ReplyState::Done);
    let base = length(&rig.doc().await.unwrap().value);
    // The last name has no comma.
    let room = LIMIT - base + 1;
    rig.world(|w| w.item(41).labels = filler(room));
    let reply = rig.ask(&rig.request("ask-1", HEAD, opened())).await;
    assert_eq!(reply.state, ReplyState::Done, "{reply:?}");
    let full = rig.doc().await.unwrap().value;
    assert_eq!(length(&full), LIMIT);

    rig.world(|w| w.item(41).labels = filler(room + 1));
    let reply = rig.ask(&rig.request("ask-2", HEAD, opened())).await;
    assert_eq!(reply.state, ReplyState::Refused);
    let doc = rig.doc().await.unwrap().value;
    assert_eq!(doc["state"], "refreshing");
    assert_eq!(doc["read"], full["read"]);
    valid("doc.forge.risk.v1", &doc);
    assert!(rig.ingress.risk.check().line().contains("too large"));
    // It is not repeated for its size.
    let calls = rig.world(|w| w.calls.len());
    rig.clock.advance(chrono::Duration::hours(1));
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert_eq!(rig.world(|w| w.calls.len()), calls);

    // The longest `refreshing` still fits, also after a restart.
    let rig = rig.restarted().await;
    let hold = rig.bus.gate(&format!("put:{DOC}"));
    let ask = |i: usize| rig.request(&format!("{i:0160}"), HEAD, opened());
    let asks = (0..65).map(ask).collect::<Vec<_>>();
    let largest = async {
        hold.reached().await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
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
    rig.world(|w| w.edit("", "2026-12-18T17:00:01Z"));
    let reply = rig.ask(&rig.request("ask-3", HEAD, opened())).await;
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
        let mut world = World::new();
        world.edit("closes #41", DATE);
        let rig = Rig::unbound(world).await.restarted().await;
        rig.read().await;
        let opened = || json!({"by":"opened"});
        rig.ask(&rig.request("ask-0", HEAD, opened())).await;
        let base = length(&rig.doc().await.unwrap().value);
        // At the limit but for `spare`.
        rig.world(|w| w.item(41).labels = filler(LIMIT - base + 1 - spare));
        let reply = rig.ask(&rig.request("ask-1", HEAD, opened())).await;
        assert_eq!(reply.state, ReplyState::Done);
        let full = rig.doc().await.unwrap().value;
        assert_eq!(length(&full), LIMIT - spare);

        // Too large now, with a new label that the document has no result for.
        rig.world(|w| w.item(41).labels.push("z".repeat(spare + 1)));
        let reply = rig.ask(&rig.request("ask-2", HEAD, opened())).await;
        assert_eq!(reply.state, ReplyState::Refused);
        let mut doc = rig.doc().await.unwrap().value;
        valid("doc.forge.risk.v1", &doc);
        assert_eq!(doc["read"], full["read"]);
        assert_eq!(doc["seen"]["whole"], false);
        doc.as_object_mut().unwrap().remove("refreshing");
        assert!(length(&doc) <= LIMIT + 64);

        // It stays so, also after a restart and beside a complete result.
        rig.world(|w| w.edit("", "2026-12-18T17:00:01Z"));
        let rig = rig.restarted().await;
        let doc = rig.current().await;
        assert_eq!(doc["read"]["complete"], true);
        assert_eq!(doc["seen"]["whole"], false);
        assert!(length(&doc) <= LIMIT);
    }
}
