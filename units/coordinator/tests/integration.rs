#![cfg(feature = "integration")]
//! The coordinator's consumption floor on a live v3 JetStream layout: an
//! upgraded durable, an added proof subject, and an answer whose own ack
//! moves the floor past its cutoff.
use futures::StreamExt;
use hgl_ai_coordinator::{Consumed, Floor, begin_coverage};
use hgl_ai_kit::{
    About, Deliveries, Draft, Hub, Message, UtcClock,
    hub::{EVENTS, nats::NatsHub},
    testing::layout::{LaidOut, Layout},
};
use serde_json::Value;
use std::{fs, sync::Arc};

fn example(name: &str) -> Value {
    serde_json::from_slice(&fs::read(format!("../../contracts/{name}.json")).unwrap()).unwrap()
}

/// Publish a contract example again under a fresh ID.
async fn publish(hub: &NatsHub, name: &str, id: &str) -> u64 {
    let e = example(name);
    let mut draft = Draft::new(e["env"]["kind"].as_str().unwrap(), e["body"].clone())
        .v(e["env"]["v"].as_u64().unwrap() as u32)
        .id(id);
    if !e["env"]["about"].is_null() {
        let about: About = serde_json::from_value(e["env"]["about"].clone()).unwrap();
        draft = draft.about(about);
    }
    if let (Some(seat), Some(role)) = (e["env"]["seat"].as_str(), e["env"]["role"].as_str()) {
        draft = draft.from_seat(seat, role);
    }
    hub.publish(draft).await.unwrap().place.seq
}

async fn next(d: &mut Deliveries) -> (Message, hgl_ai_kit::Delivery) {
    let d = d.next().await.unwrap().unwrap();
    (d.message.clone().unwrap(), d)
}

const ISSUE: &str = "forge/evt.forge.issue.v1.examples/ok/closed";
const RECEIPT: &str = "roles/evt.roles.receipt.v2.examples/ok/findings";
const RULES: &str = "rules/evt.rules.changed.v1.examples/ok/hold-ended";

#[tokio::test]
async fn the_floor_counts_only_what_this_durable_was_given() {
    let layout = Layout::read("../../contracts".as_ref()).unwrap();
    let live = LaidOut::start(&layout, &["coordinator", "forge", "rules", "bridge.host-a"]).await;
    let hub = live
        .connect("coordinator", Arc::new(UtcClock))
        .await
        .unwrap();
    let forge = live.connect("forge", Arc::new(UtcClock)).await.unwrap();
    let rules = live.connect("rules", Arc::new(UtcClock)).await.unwrap();
    let bridge = live
        .connect("bridge.host-a", Arc::new(UtcClock))
        .await
        .unwrap();
    let slice_two = ["evt.forge.issue".to_owned()];
    let slice_three = ["evt.forge.issue".to_owned(), "evt.roles.receipt".to_owned()];

    // Slice 2 never takes receipts. Acking a later issue still moves its
    // floor past a receipt it was never given.
    let mut old = hub.consume("coordinator", &slice_two).await.unwrap();
    let skipped = publish(&bridge, RECEIPT, "skipped-receipt").await;
    let issue = publish(&forge, ISSUE, "issue-after-receipt").await;
    let (m, d) = next(&mut old).await;
    assert_eq!(m.place.seq, issue);
    d.ack().await.unwrap();
    let at = |seq| hgl_ai_kit::Place::new(EVENTS, seq);
    assert!(
        hub.settled("coordinator", "coordinator", &at(skipped))
            .await
            .unwrap()
    );
    drop(old);

    // The upgraded durable resumes after its last delivery: the skipped
    // receipt never comes, and coverage starts at its first delivery.
    let mut new = hub.consume("coordinator", &slice_three).await.unwrap();
    let trigger = publish(&forge, ISSUE, "issue-after-upgrade").await;
    let (m, d) = next(&mut new).await;
    assert_eq!(m.place.seq, trigger);
    begin_coverage(&hub, m.place.seq).await.unwrap();
    d.ack().await.unwrap();
    // The settled floor would credit a request before the upgrade.
    assert!(!Floor.through(&hub, issue, skipped).await.unwrap());

    // A cutoff on an unconsumed subject, then the only later event: the
    // answer itself. Routing runs before its ack, so its floor is short.
    let cutoff = publish(&rules, RULES, "cutoff-elsewhere").await;
    let answer = publish(&bridge, RECEIPT, "fresh-answer").await;
    let (m, d) = next(&mut new).await;
    assert_eq!(m.place.seq, answer);
    assert!(!Floor.through(&hub, trigger, cutoff).await.unwrap());
    d.ack().await.unwrap();
    // Its ack is enough: no later event is needed, and the recheck that
    // routing published comes after it.
    assert!(Floor.through(&hub, trigger, cutoff).await.unwrap());
    // Still nothing before coverage began.
    assert!(!Floor.through(&hub, issue, cutoff).await.unwrap());

    // A restarted service sees the same coverage and the same floor.
    drop(new);
    let again = live
        .connect("coordinator", Arc::new(UtcClock))
        .await
        .unwrap();
    begin_coverage(&again, answer + 1).await.unwrap();
    assert!(Floor.through(&again, trigger, cutoff).await.unwrap());
    assert!(!Floor.through(&again, issue, cutoff).await.unwrap());
}
